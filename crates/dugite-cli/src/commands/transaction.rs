use super::address_text::{payment_address, shelley_payment_address};
use super::balance::{self, Unbalanced};
use super::envelope::{NodeNetwork, NodeSocket};
use super::min_fee::{elements, entries, pairs, Measured, Parameters};
use super::query::connect_and_acquire;
use super::script_file::Script;
use super::script_options::ScriptOptions;
use super::script_witnesses::{Purpose, ScriptWitnesses};
use super::stake_address_info::StakeAddress;
use super::tx_file::{write_envelope, Envelope, TxEra, TxFile, SUB_TRANSACTIONS};
use super::tx_outs::{Datum, TxOut, TxOuts};
use super::{cost_models, key_file, script_data, sub_transaction, vote_files};
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::transaction::{ExUnits, PlutusData};
use dugite_primitives::value::{AssetName, Value};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::tx_metadata::{self, Json};

/// The value of the options for the balance of an account
const ACCOUNT_BALANCE: &str = "STAKE_ADDRESS{=LOVELACE|>=LOWER|<UPPER|>=LOWER,<UPPER}";

#[derive(Args, Debug)]
pub struct TransactionCmd {
    #[command(subcommand)]
    command: TxSubcommand,
}

/// Arguments shared between `transaction build` and `transaction build-raw`.
///
/// Both subcommands accept the exact same flags and produce the same output;
/// only `build-raw` also does so without a `--tx-out`.
/// `build-raw` exists for cardano-cli naming compatibility — many downstream
/// scripts and tools invoke `cardano-cli transaction build-raw` specifically.
///
/// Auto-balance mode: when `--socket-path` is provided and `--fee` is NOT
/// explicitly set, the command connects to the node, queries UTxO values for
/// the given inputs and the current protocol parameters, computes the fee
/// automatically, derives a change output, and writes a balanced transaction.
/// If `--fee` IS set the outputs are written as given, and `--change-address` is refused.
#[derive(Args, Debug)]
struct BuildArgs {
    /// Inputs, mint, certificates, withdrawals, votes and proposals, with their scripts
    #[command(flatten)]
    scripts: ScriptOptions,
    #[command(flatten)]
    tx_outs: TxOuts,
    /// Change address (required for auto-balance mode)
    #[arg(long)]
    change_address: Option<String>,
    /// Fee amount in lovelace.
    ///
    /// When omitted and `--socket-path` is set the fee is computed
    /// automatically from protocol parameters (auto-balance mode).
    /// Without `--socket-path` it is required.
    #[arg(long, value_parser = digits)]
    fee: Option<u64>,
    /// The first slot in which the transaction is valid
    #[arg(long, value_parser = whole_number)]
    invalid_before: Option<u64>,
    /// Time-to-live (slot number)
    #[arg(long, visible_alias = "invalid-hereafter", value_parser = whole_number)]
    ttl: Option<u64>,
    /// Use the "no schema" conversion from JSON to tx metadata (default).
    #[arg(long, conflicts_with = "json_metadata_detailed_schema")]
    json_metadata_no_schema: bool,
    /// Use the "detailed schema" conversion from JSON to tx metadata.
    #[arg(long)]
    json_metadata_detailed_schema: bool,
    /// Filepath of the metadata file, in JSON format. May be repeated.
    ///
    /// Each top-level key is a metadata label. When several metadata files
    /// give the same label, the file given first wins, as in cardano-cli.
    #[arg(
        long,
        value_name = "FILEPATH",
        alias = "metadata-file",
        value_parser = tx_metadata::parse_metadata_json_file_arg
    )]
    metadata_json_file: Vec<tx_metadata::MetadataFileArg>,
    /// Filepath of the metadata, in raw CBOR format. May be repeated.
    #[arg(
        long,
        value_name = "FILEPATH",
        value_parser = tx_metadata::parse_metadata_cbor_file_arg
    )]
    metadata_cbor_file: Vec<tx_metadata::MetadataFileArg>,
    /// Collateral inputs for Plutus scripts (format: tx_hash#index)
    #[arg(long)]
    tx_in_collateral: Vec<String>,
    /// Output that gets back what is left of the collateral if a Plutus script fails (format as
    /// --tx-out)
    #[arg(long, value_name = "TX_OUT")]
    tx_out_return_collateral: Option<String>,
    /// Lovelace that the transaction loses if a Plutus script fails
    #[arg(long, value_name = "LOVELACE", value_parser = digits)]
    tx_total_collateral: Option<u64>,
    /// The Plutus scripts succeed (the default)
    #[arg(long, conflicts_with = "script_invalid")]
    script_valid: bool,
    /// A Plutus script fails. If a node takes the transaction, the collateral is lost
    #[arg(long)]
    script_invalid: bool,
    /// Signing key file of a required signer: a payment, stake pool or genesis delegate key. May be
    /// repeated. The transaction gets the hash of its verification key, no signature
    #[arg(long, value_name = "FILE")]
    required_signer: Vec<PathBuf>,
    /// Required signers (key hash hex)
    #[arg(long)]
    required_signer_hash: Vec<String>,
    /// Script file for the auxiliary data. May be repeated. Only native scripts are written, as in
    /// cardano-cli
    #[arg(long, value_name = "FILE")]
    auxiliary_script_file: Vec<PathBuf>,
    /// The lovelace in the treasury, which Plutus scripts can see. If it is not the right one, a
    /// node refuses the transaction
    #[arg(long, value_name = "LOVELACE", value_parser = digits)]
    current_treasury_value: Option<u64>,
    /// Lovelace that the transaction gives to the treasury
    #[arg(long, value_name = "LOVELACE", value_parser = digits)]
    treasury_donation: Option<u64>,
    /// Reference inputs visible to Plutus scripts but not consumed (CIP-31).
    /// Format: tx_hash#index (repeatable).
    #[arg(long)]
    read_only_tx_in_reference: Vec<String>,
    /// Filepath of the JSON-encoded protocol parameters file.
    ///
    /// Required when the transaction uses Plutus scripts (as in
    /// cardano-cli): the script integrity hash covers the cost models of the
    /// languages used. With `--socket-path` and no file, the parameters are
    /// taken from the node instead.
    #[arg(long, value_name = "FILEPATH")]
    protocol_params_file: Option<PathBuf>,
    /// Dijkstra: a signed sub-transaction, which becomes part of this transaction. May be repeated.
    /// They apply in the order given, before the transaction itself
    #[arg(long, value_name = "FILE")]
    signed_sub_tx_file: Vec<PathBuf>,
    /// Dijkstra: lovelace that goes to a registered account. May be repeated, once for an account
    #[arg(long, value_name = "STAKE_ADDRESS+LOVELACE")]
    direct_deposit: Vec<String>,
    /// Dijkstra: what the balance of an account must be before the withdrawals, certificates and
    /// deposits of this transaction, but after its sub-transactions. The lower bound is still
    /// allowed, the upper one is not. May be repeated, once for an account
    #[arg(long, value_name = ACCOUNT_BALANCE)]
    account_balance_interval: Vec<String>,
    /// Dijkstra: the same for the balance before the sub-transactions
    #[arg(long, value_name = ACCOUNT_BALANCE)]
    starting_account_balance_interval: Vec<String>,
    /// Write canonical CBOR (RFC 7049, section 3.9)
    #[arg(long)]
    out_canonical_cbor: bool,
    /// Output file for the transaction, which has no signatures yet
    #[arg(long)]
    out_file: PathBuf,
    // ── Node connection args (used for auto-balance) ──────────────────────────
    /// With a socket and without `--fee`, `build` calculates the fee and the change. `build-raw`
    /// does not look at the environment variable.
    #[command(flatten)]
    socket: NodeSocket,
    #[command(flatten)]
    network: NodeNetwork,
    /// Not supported yet, refused before any file is written. The costs are computed by the
    /// program that builds the transaction, not by the node; `cardano-cli conway transaction
    /// calculate-plutus-script-cost` computes them for a transaction file.
    #[arg(long)]
    calculate_plutus_script_cost: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
enum TxSubcommand {
    /// Build a transaction body (alias: build-raw)
    Build(BuildArgs),
    /// Build a transaction body — cardano-cli compatible alias for `build`
    ///
    /// Accepts the same arguments as `transaction build` and produces identical
    /// output, also without a `--tx-out`. Provided for compatibility with scripts that call
    /// `cardano-cli transaction build-raw`.
    BuildRaw(BuildArgs),
    /// Sign a transaction
    Sign {
        /// Transaction file to sign. The signatures that it has stay in it
        #[arg(long, visible_alias = "tx-file")]
        tx_body_file: PathBuf,
        /// Signing key files
        #[arg(long, num_args = 1..)]
        signing_key_file: Vec<PathBuf>,
        /// Output file for signed transaction
        #[arg(long)]
        out_file: PathBuf,
    },
    /// Submit a transaction
    Submit {
        /// Signed transaction file
        #[arg(long)]
        tx_file: PathBuf,
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: NodeNetwork,
    },
    /// Calculate transaction hash
    #[command(name = "txid")]
    Txid {
        /// Transaction file
        #[arg(long, visible_alias = "tx-body-file")]
        tx_file: PathBuf,
    },
    /// Calculate the minimum fee for a transaction
    CalculateMinFee {
        /// Transaction body or transaction file
        #[arg(long)]
        tx_body_file: PathBuf,
        /// Number of verification key witnesses that the transaction still gets
        #[arg(long)]
        witness_count: u64,
        /// Number of Byron witnesses that the transaction still gets
        #[arg(long, default_value_t = 0)]
        byron_witness_count: u64,
        /// Size in bytes of the reference scripts that the transaction uses, all together
        #[arg(long, default_value_t = 0)]
        reference_script_size: u32,
        /// Protocol parameters file (JSON output of `query protocol-parameters`)
        #[arg(long)]
        protocol_params_file: PathBuf,
        /// Print JSON (the default)
        #[arg(long, group = "format")]
        output_json: bool,
        /// Print text
        #[arg(long, group = "format")]
        output_text: bool,
        /// Print YAML
        #[arg(long, group = "format")]
        output_yaml: bool,
        /// Write the fee to a file and not to stdout
        #[arg(long)]
        out_file: Option<PathBuf>,
        /// Has no effect, as in cardano-cli
        #[arg(long)]
        tx_in_count: Option<u64>,
        /// Has no effect, as in cardano-cli
        #[arg(long)]
        tx_out_count: Option<u64>,
        /// Has no effect, as in cardano-cli
        #[arg(long)]
        mainnet: bool,
        /// Has no effect, as in cardano-cli
        #[arg(long, conflicts_with = "mainnet")]
        testnet_magic: Option<u64>,
    },
    /// Calculate the minimum lovelace required for a UTxO output
    ///
    /// `(160 + size of the output) * utxoCostPerByte`, with the output as it is in a transaction.
    CalculateMinRequiredUtxo {
        /// Protocol parameters file (JSON output of `query protocol-parameters`)
        #[arg(long)]
        protocol_params_file: PathBuf,
        #[command(flatten)]
        tx_out: TxOuts,
    },
    /// View transaction contents
    View {
        /// Transaction file
        #[arg(long)]
        tx_file: PathBuf,
    },
    /// Create a transaction witness
    Witness {
        /// Transaction body file to witness
        #[arg(long)]
        tx_body_file: PathBuf,
        /// Signing key file
        #[arg(long)]
        signing_key_file: PathBuf,
        /// Output witness file
        #[arg(long)]
        out_file: PathBuf,
    },
    /// Assemble a transaction from a body and witnesses
    Assemble {
        /// Transaction body file
        #[arg(long)]
        tx_body_file: PathBuf,
        /// Witness files
        #[arg(long, num_args = 1..)]
        witness_file: Vec<PathBuf>,
        /// Output signed transaction file
        #[arg(long)]
        out_file: PathBuf,
    },
    /// Get the policy ID from a script file
    Policyid {
        /// Script file
        #[arg(long)]
        script_file: PathBuf,
    },
    /// Print the hash of a datum
    #[command(group = clap::ArgGroup::new("script_data").required(true))]
    HashScriptData {
        /// File with the script data in CBOR; the hash is taken over its bytes
        #[arg(long, value_name = "CBOR_FILE", group = "script_data")]
        script_data_cbor_file: Option<PathBuf>,
        /// File with the script data in JSON, in the detailed schema: `{"int": 42}`
        #[arg(long, value_name = "JSON_FILE", group = "script_data")]
        script_data_file: Option<PathBuf>,
        /// The script data as JSON without a schema: `42`
        #[arg(
            long,
            value_name = "JSON_VALUE",
            group = "script_data",
            allow_hyphen_values = true
        )]
        script_data_value: Option<String>,
    },
}

/// Parse a tx input string "tx_hash#index" into (hash, index)
pub(super) fn parse_tx_input(s: &str) -> Result<(Hash32, u32)> {
    let parts: Vec<&str> = s.split('#').collect();
    if parts.len() != 2 {
        bail!("Invalid tx input format: '{s}'. Expected tx_hash#index");
    }
    let hash_bytes = hex::decode(parts[0])?;
    if hash_bytes.len() != 32 {
        bail!(
            "Invalid transaction hash length: {} bytes",
            hash_bytes.len()
        );
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&hash_bytes);
    let hash = Hash32::from_bytes(arr);
    let index: u32 = parts[1].parse()?;
    Ok((hash, index))
}

/// Parsed transaction output with optional multi-asset tokens
#[derive(Clone, Debug)]
pub(crate) struct ParsedTxOutput {
    pub(crate) address: String,
    pub(crate) lovelace: u64,
    /// Native tokens: Vec<(policy_hex, asset_name_hex, quantity)>
    pub(crate) tokens: Vec<(String, String, u64)>,
    pub(crate) datum: Option<OutputDatum>,
    /// Reference script (CIP-33)
    pub(crate) script_ref: Option<Script>,
}

/// The datum of an output.
#[derive(Clone, Debug)]
pub(crate) enum OutputDatum {
    /// Its CBOR (CIP-32)
    Inline(Vec<u8>),
    Hash(Hash32),
}

/// Parse `address+value`. The value is what cardano-cli takes: terms with a `+` between them, each
/// `5000000`, `5000000 lovelace` or `3 policy_id.asset_name`, added up. A `-` before a term takes it
/// off, but no sum can be below 0. A space or that `-` may take the place of the first `+`.
/// `policy_id.asset_name 3`, with the quantity last, is dugite-cli's own.
fn parse_tx_output(s: &str) -> Result<ParsedTxOutput> {
    let end = s
        .find(|c: char| matches!(c, '+' | '-') || c.is_whitespace())
        .with_context(|| {
            format!("Invalid tx output format: '{s}'. Expected address+amount[+tokens]")
        })?;
    let (address, value) = s.split_at(end);
    payment_address("--tx-out", address)?;
    let value = value.trim_start();
    let value = value.strip_prefix('+').unwrap_or(value);

    let mut lovelace: Option<i128> = None;
    let mut tokens: Vec<(String, String, i128)> = Vec::new();
    for term in value.split('+') {
        let (sign, unsigned) = match term.trim_start().strip_prefix('-') {
            Some(unsigned) => (-1, unsigned),
            None => (1, term),
        };
        let words: Vec<&str> = unsigned.split_whitespace().collect();
        let (quantity, asset) = match words[..] {
            [quantity] | [quantity, "lovelace"] => (quantity, None),
            [quantity, asset] if quantity.parse::<u64>().is_ok() => (quantity, Some(asset)),
            [asset, quantity] if sign == 1 => (quantity, Some(asset)),
            _ => bail!("Invalid amount '{term}' in '{s}'"),
        };
        let quantity: u64 = quantity
            .parse()
            .with_context(|| format!("Invalid quantity '{quantity}' in '{s}'"))?;
        let quantity = sign * i128::from(quantity);
        let Some(asset) = asset else {
            lovelace = Some(lovelace.unwrap_or(0) + quantity);
            continue;
        };
        let (policy, name) = asset.split_once('.').unwrap_or((asset, ""));
        if policy.len() != 56 {
            bail!(
                "Invalid policy ID length: expected 56 hex chars, got {}",
                policy.len()
            );
        }
        hex::decode(policy).with_context(|| format!("Invalid policy ID '{policy}'"))?;
        let bytes = hex::decode(name).with_context(|| format!("Invalid asset name '{name}'"))?;
        if bytes.len() > 32 {
            bail!("The asset name '{name}' is longer than 32 bytes");
        }
        let (policy, name) = (policy.to_ascii_lowercase(), name.to_ascii_lowercase());
        match tokens
            .iter_mut()
            .find(|(p, n, _)| (p, n) == (&policy, &name))
        {
            Some((_, _, sum)) => *sum += quantity,
            None => tokens.push((policy, name, quantity)),
        }
    }

    let sum = |sum: i128, asset: &str| match u64::try_from(sum) {
        Ok(sum) => Ok(sum),
        Err(_) if sum < 0 => bail!("the {asset} in '{s}' adds up to {sum}, which is below 0"),
        Err(_) => bail!("the amounts in '{s}' are too large"),
    };
    Ok(ParsedTxOutput {
        address: address.to_string(),
        lovelace: sum(
            lovelace.with_context(|| format!("no lovelace in '{s}'"))?,
            "lovelace",
        )?,
        tokens: tokens
            .into_iter()
            .map(|(policy, name, quantity)| {
                let quantity = sum(quantity, &format!("asset {policy}.{name}"))?;
                Ok((policy, name, quantity))
            })
            .collect::<Result<_>>()?,
        datum: None,
        script_ref: None,
    })
}

/// A `--tx-out` with its datum and its script, and the datum that the transaction gets with it.
fn read_output(out: &TxOut) -> Result<(ParsedTxOutput, Option<Vec<u8>>)> {
    let mut output = parse_tx_output(&out.text)?;
    let hash = |datum: &[u8]| OutputDatum::Hash(dugite_primitives::hash::blake2b_256(datum));
    let mut embedded = None;
    output.datum = match &out.datum {
        None => None,
        Some(Datum::Inline(data)) => Some(OutputDatum::Inline(data.read()?)),
        Some(Datum::HashOf(data)) => Some(hash(&data.read()?)),
        Some(Datum::Embedded(data)) => Some(hash(embedded.insert(data.read()?))),
        Some(Datum::Hash(text)) => {
            let hash = Hash32::from_hex(text)
                .with_context(|| format!("--tx-out-datum-hash '{text}' is not a hash"))?;
            Some(OutputDatum::Hash(hash))
        }
    };
    output.script_ref = out
        .reference_script_file
        .as_ref()
        .map(|path| Script::read(path))
        .transpose()?;
    Ok((output, embedded))
}

/// Load a Conway proposal file (text envelope) and return the raw CBOR bytes.
fn load_proposal_file(path: &Path) -> Result<Vec<u8>> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Failed to read proposal file '{}': {e}", path.display()))?;
    let env: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| anyhow::anyhow!("Invalid JSON in proposal file '{}': {e}", path.display()))?;
    let type_str = env["type"].as_str().unwrap_or("");
    // cardano-cli 11.7 writes proposal files as "Governance proposal".
    if !type_str.to_ascii_lowercase().contains("proposal") {
        bail!(
            "Expected a proposal file but got type '{}' in '{}'",
            type_str,
            path.display()
        );
    }
    let cbor_hex = env["cborHex"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing cborHex in '{}'", path.display()))?;
    hex::decode(cbor_hex)
        .map_err(|e| anyhow::anyhow!("Invalid hex in proposal file '{}': {e}", path.display()))
}

/// The value of an output, in the ledger's order and without the assets of quantity 0.
fn output_value(output: &ParsedTxOutput) -> Result<Value> {
    let mut value = Value::lovelace(output.lovelace);
    for (policy, name, quantity) in &output.tokens {
        if *quantity > 0 {
            let assets = value.multi_asset.entry(Hash28::from_hex(policy)?);
            let name = AssetName(hex::decode(name)?);
            *assets.or_default().entry(name).or_insert(0) += quantity;
        }
    }
    Ok(value)
}

/// The number of `--fee`: only digits, as in cardano-cli.
fn digits(s: &str) -> Result<u64, String> {
    if !s.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("'{s}' is not a number of digits only"));
    }
    whole_number(s)
}

/// A number as cardano-cli reads it: digits, without a sign.
fn whole_number(s: &str) -> Result<u64, String> {
    let digits = s.trim();
    if digits.starts_with('+') {
        return Err(format!("'{digits}' has a sign"));
    }
    digits.parse().map_err(|e| format!("'{digits}': {e}"))
}

// ─── Haskell Set / OSet encoding ────────────────────────────────────────────
//
// cardano-cli 11.7 hands the transaction to the ledger encoder, so every
// Set-typed field is written by cardano-ledger rev 95b369053fd3:
//
// `libs/cardano-ledger-binary/src/Cardano/Ledger/Binary/Encoding/Encoder.hs`
//   L442-443  lengthThreshold = 23
//   L464-467  variableListLenEncoding len contents =
//               if len <= lengthThreshold
//                 then exactListLenEncoding len contents
//                 else encodeListLenIndef <> contents <> encodeBreak
//   L479-490  encodeSet: at PV >= 9 `encodeTag setTag <> varLenSetEncoding`,
//             folding the `Set` in ascending `Ord` order (`foldMap'`).
//   L499-507  encodeList: definite up to 23 elements, indefinite above.
//
// `libs/cardano-data/src/Data/OSet/Strict.hs`
//   L112-113  encCBOR (OSet seq _set) = encodeTag setTag <> encodeStrictSeq encCBOR seq
//             (`encodeStrictSeq` is `encodeSeq`, Encoder.hs L513-517, the same
//             `variableListLenEncoding`), tagged at every version.
//   L198-199  fromFoldable = F.foldl' snoc empty, and `snoc` (L170-175) skips an
//             element already present: insertion order, first occurrence wins.

/// Write `tag(258)` and a `variableListLenEncoding` list of pre-encoded
/// elements: a definite array up to 23 elements, `9f .. ff` above.
pub(super) fn write_tagged_set(buf: &mut Vec<u8>, elems: &[Vec<u8>]) {
    buf.extend_from_slice(&[0xd9, 0x01, 0x02]);
    write_var_len_list(buf, elems);
}

/// `variableListLenEncoding` of pre-encoded elements (no tag).
pub(super) fn write_var_len_list(buf: &mut Vec<u8>, elems: &[Vec<u8>]) {
    let head = dugite_serialization::encode_array_header(elems.len());
    write_var_len(buf, 0x9f, &head, elems);
}

/// `variableMapLenEncoding` of pre-encoded entries, each a key and its value: a definite map
/// up to 23 entries, `bf .. ff` above.
pub(super) fn write_var_len_map(buf: &mut Vec<u8>, entries: &[Vec<u8>]) {
    let head = dugite_serialization::encode_map_header(entries.len());
    write_var_len(buf, 0xbf, &head, entries);
}

fn write_var_len(buf: &mut Vec<u8>, open: u8, head: &[u8], items: &[Vec<u8>]) {
    let definite = items.len() <= 23;
    if definite {
        buf.extend_from_slice(head);
    } else {
        buf.push(open);
    }
    for item in items {
        buf.extend_from_slice(item);
    }
    if !definite {
        buf.push(0xff);
    }
}

/// A Haskell `Set` built from command-line values: ascending, duplicates
/// dropped.
pub(super) fn ledger_set<T: Ord + Clone>(items: &[T]) -> Vec<T> {
    items
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<T>>()
        .into_iter()
        .collect()
}

/// A Haskell `OSet` built with `fromFoldable`: insertion order, the first
/// occurrence of a duplicate kept.
pub(super) fn ordered_set(items: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut seen = std::collections::HashSet::new();
    items
        .iter()
        .filter(|i| seen.insert(i.as_slice()))
        .cloned()
        .collect()
}

/// A CBOR byte string.
pub(super) fn cbor_bytes(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len() + 9);
    minicbor::Encoder::new(&mut out)
        .bytes(b)
        .expect("infallible");
    out
}

/// `TxIn` as the ledger encodes it: `[txid, index]`.
fn encode_tx_in((hash, index): &(Hash32, u32)) -> Vec<u8> {
    let mut b = Vec::with_capacity(38);
    let mut e = minicbor::Encoder::new(&mut b);
    e.array(2).expect("infallible");
    e.bytes(hash.as_bytes()).expect("infallible");
    e.u32(*index).expect("infallible");
    b
}

/// A `Set TxIn` (body keys 0, 13, 18). `TxIn`'s derived `Ord` compares the
/// transaction id, then the index, as the tuple order here does.
fn write_tx_in_set(buf: &mut Vec<u8>, inputs: &[(Hash32, u32)]) {
    let elems: Vec<Vec<u8>> = ledger_set(inputs).iter().map(encode_tx_in).collect();
    write_tagged_set(buf, &elems);
}

/// The vkey witness set (witness-set key 0) as the ledger writes it.
///
/// cardano-ledger rev 95b369053fd3,
/// `libs/cardano-ledger-core/src/Cardano/Ledger/Keys/WitVKey.hs` L71-81:
/// `compare` orders by `wvkKeyHash` (the Blake2b-224 of the verification
/// key), then by the signature's hash. Two witnesses by one key on one body
/// are the same witness (Ed25519 signing is deterministic), so the second is
/// a duplicate and the `Set` drops it.
pub(super) fn write_vkey_witness_set(buf: &mut Vec<u8>, witnesses: &[(Vec<u8>, Vec<u8>)]) {
    let mut keyed: Vec<(Hash28, &[u8], Vec<u8>)> = witnesses
        .iter()
        .map(|(vk, sig)| {
            let mut b = Vec::with_capacity(102);
            let mut e = minicbor::Encoder::new(&mut b);
            e.array(2).expect("infallible");
            e.bytes(vk).expect("infallible");
            e.bytes(sig).expect("infallible");
            (dugite_primitives::hash::blake2b_224(vk), sig.as_slice(), b)
        })
        .collect();
    keyed.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            dugite_primitives::hash::blake2b_256(a.1)
                .cmp(&dugite_primitives::hash::blake2b_256(b.1))
        })
    });
    keyed.dedup_by(|a, b| a.2 == b.2);
    let elems: Vec<Vec<u8>> = keyed.into_iter().map(|(_, _, b)| b).collect();
    write_tagged_set(buf, &elems);
}

/// An output as it is in the transaction body.
fn encode_output(output: &ParsedTxOutput) -> Result<Vec<u8>> {
    let mut encoded = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut encoded);
    let value = dugite_serialization::encode_value(&output_value(output)?);
    let addr_bytes = payment_address("--tx-out", &output.address)?.to_bytes();

    let is_inline = matches!(output.datum, Some(OutputDatum::Inline(_)));
    let needs_map_format = is_inline || output.script_ref.is_some();

    if needs_map_format {
        // Post-Alonzo map format: {0: address, 1: value, ?2: datum_option, ?3: script_ref}
        let mut map_count = 2u64; // 0: address, 1: value (always present)
        if output.datum.is_some() {
            map_count += 1;
        }
        if output.script_ref.is_some() {
            map_count += 1;
        }
        enc.map(map_count)?;

        // Key 0: address
        enc.u32(0)?;
        enc.bytes(&addr_bytes)?;

        // Key 1: value
        enc.u32(1)?;
        enc.writer_mut().extend_from_slice(&value);

        // Key 2: [0, hash] or, for an inline datum, [1, #6.24(datum_cbor)]
        if let Some(datum) = &output.datum {
            enc.u32(2)?;
            enc.array(2)?;
            match datum {
                OutputDatum::Hash(hash) => {
                    enc.u64(0)?;
                    enc.bytes(hash.as_bytes())?;
                }
                OutputDatum::Inline(datum_cbor) => {
                    enc.u64(1)?;
                    enc.tag(minicbor::data::Tag::new(24))?;
                    enc.bytes(datum_cbor)?;
                }
            }
        }

        // Key 3: script_ref — #6.24([script_type, script])
        if let Some(ref script) = output.script_ref {
            enc.u32(3)?;
            enc.tag(minicbor::data::Tag::new(24))?;
            enc.bytes(&script.reference_cbor())?;
        }
    } else {
        // [address, value], or [address, value, datum hash]
        let hash = match &output.datum {
            Some(OutputDatum::Hash(hash)) => Some(hash),
            _ => None,
        };
        enc.array(2 + u64::from(hash.is_some()))?;
        enc.bytes(&addr_bytes)?;
        enc.writer_mut().extend_from_slice(&value);
        if let Some(hash) = hash {
            minicbor::Encoder::new(&mut encoded).bytes(hash.as_bytes())?;
        }
    }
    Ok(encoded)
}

/// The fields that few transactions have.
#[derive(Debug, Default)]
struct RareFields {
    collateral_return: Option<ParsedTxOutput>,
    total_collateral: Option<u64>,
    invalid_before: Option<u64>,
    current_treasury_value: Option<u64>,
    treasury_donation: Option<u64>,
    /// `None` in Conway
    dijkstra: Option<DijkstraFields>,
}

/// The fields that only a Dijkstra transaction has.
#[derive(Debug, Default)]
struct DijkstraFields {
    /// The signed ones, as they are in their files
    sub_transactions: Vec<Vec<u8>>,
    /// Account and lovelace, in the ledger's order as in the next two
    direct_deposits: Vec<(Vec<u8>, Vec<u8>)>,
    account_balance_intervals: Vec<(Vec<u8>, Vec<u8>)>,
    starting_account_balance_intervals: Vec<(Vec<u8>, Vec<u8>)>,
}

impl DijkstraFields {
    fn new(
        sub_transactions: &[PathBuf],
        direct_deposits: &[String],
        intervals: &[String],
        starting_intervals: &[String],
    ) -> Result<Self> {
        let mut fields = Self {
            direct_deposits: by_account("--direct-deposit", direct_deposits, |text| {
                let (account, lovelace) = parse_withdrawal(text)?;
                Ok((account, dugite_serialization::encode_uint(lovelace)))
            })?,
            account_balance_intervals: by_account(
                "--account-balance-interval",
                intervals,
                parse_account_balance,
            )?,
            starting_account_balance_intervals: by_account(
                "--starting-account-balance-interval",
                starting_intervals,
                parse_account_balance,
            )?,
            sub_transactions: Vec::new(),
        };
        let mut ids = Vec::new();
        for path in sub_transactions {
            let (id, cbor) = sub_transaction::read_signed(path)?;
            if ids.contains(&id) {
                bail!("the sub-transaction {} is given twice", hex::encode(id));
            }
            ids.push(id);
            fields.sub_transactions.push(cbor);
        }
        Ok(fields)
    }

    /// The fields that are there, with their keys, in the order of the body.
    fn entries(&self) -> Vec<(u64, Vec<u8>)> {
        let mut fields = Vec::new();
        if !self.sub_transactions.is_empty() {
            // An `OMap`, written as its elements alone, without the tag of a set.
            let mut list = Vec::new();
            write_var_len_list(&mut list, &self.sub_transactions);
            fields.push((SUB_TRANSACTIONS, list));
        }
        for (key, accounts) in [
            (25, &self.direct_deposits),
            (26, &self.account_balance_intervals),
            (27, &self.starting_account_balance_intervals),
        ] {
            if !accounts.is_empty() {
                let entries: Vec<Vec<u8>> = accounts
                    .iter()
                    .map(|(account, value)| [&cbor_bytes(account)[..], value].concat())
                    .collect();
                let mut map = Vec::new();
                write_var_len_map(&mut map, &entries);
                fields.push((key, map));
            }
        }
        fields
    }
}

/// The values of `option`, in the order of the ledger's `Map AccountAddress`.
fn by_account(
    option: &str,
    texts: &[String],
    parse: impl Fn(&str) -> Result<(Vec<u8>, Vec<u8>)>,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut accounts: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for text in texts {
        let (account, value) = parse(text).with_context(|| format!("{option} '{text}'"))?;
        if accounts.iter().any(|(other, _)| *other == account) {
            bail!("{option} '{text}': the account is given twice");
        }
        accounts.push((account, value));
    }
    accounts
        .sort_by(|a, b| dugite_primitives::redeemer_order::cmp_reward_account_ledger(&a.0, &b.0));
    Ok(accounts)
}

/// `STAKE_ADDRESS` and what its balance must be: `=N`, `>=N`, `<N` or `>=N,<M`. In CBOR a number,
/// or both bounds with `null` for the one that is not given (cardano-ledger 12.0.1
/// `Dijkstra/Scripts.hs` L684-689).
fn parse_account_balance(text: &str) -> Result<(Vec<u8>, Vec<u8>)> {
    let at = text
        .find(['=', '<', '>'])
        .with_context(|| format!("expected {ACCOUNT_BALANCE}"))?;
    let (address, condition) = text.split_at(at);
    let account = StakeAddress::parse(address)?.to_bytes();
    let number = |text: &str| digits(text).map_err(|e| anyhow::anyhow!("{e}"));
    let encode = dugite_serialization::encode_uint;
    let null = || vec![0xf6];
    let value = if let Some(exact) = condition.strip_prefix('=') {
        encode(number(exact)?)
    } else if let Some(upper) = condition.strip_prefix('<') {
        [vec![0x82], null(), encode(number(upper)?)].concat()
    } else {
        let bounds = condition
            .strip_prefix(">=")
            .with_context(|| format!("expected {ACCOUNT_BALANCE}"))?;
        match bounds.split_once(",<") {
            None => [vec![0x82], encode(number(bounds)?), null()].concat(),
            Some((lower, upper)) => {
                let (lower, upper) = (number(lower)?, number(upper)?);
                if lower >= upper {
                    bail!("the lower bound must be less than the upper bound");
                }
                [vec![0x82], encode(lower), encode(upper)].concat()
            }
        }
    };
    Ok((account, value))
}

/// Build a CBOR transaction body, byte for byte as cardano-cli does.
///
/// Keys are written in the ledger encoder's order, not numerically:
/// cardano-ledger rev 95b369053fd3,
/// `eras/conway/impl/src/Cardano/Ledger/Conway/TxBody.hs` L598-617
/// (`encodeTxBodyRaw`): 0, 13, 18, 1, 16, 17, 2, 3, 4, 5, 8, 14, 9, 11, 7, 15,
/// 19, 20, 21, 22. Inputs (0), collateral (13), reference inputs (18) and
/// required signers (14) are `Set`s; certificates (4) and proposal
/// procedures (20) are `OSet`s.
///
/// Dijkstra has the same order, its own fields after it (cardano-ledger 12.0.1
/// `Dijkstra/TxBody.hs` L489-523), and credentials in key 14, the guards.
#[allow(clippy::too_many_arguments)]
fn build_tx_body_cbor(
    inputs: &[(Hash32, u32)],
    outputs: &[ParsedTxOutput],
    fee: u64,
    ttl: Option<u64>,
    certificates: &[Vec<u8>],
    withdrawals: &[(Vec<u8>, u64)],
    auxiliary_data: Option<&[u8]>,
    collateral_inputs: &[(Hash32, u32)],
    required_signers: &[Vec<u8>],
    mint: &[MintEntry],
    script_data_hash: Option<&Hash32>,
    reference_inputs: &[(Hash32, u32)],
    votes: &[Vec<u8>],
    proposals: &[Vec<u8>],
    rare: &RareFields,
) -> Result<Vec<u8>> {
    // The ledger leaves out a donation of 0, but not a treasury of 0.
    let donation = rare.treasury_donation.filter(|donation| *donation > 0);
    let mut buf = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut buf);

    let dijkstra = rare.dijkstra.as_ref().map(DijkstraFields::entries);

    // Transaction body map fields:
    // 0: inputs, 1: outputs, 2: fee, 3: ttl, 4: certificates, 5: withdrawals,
    // 7: auxiliary_data_hash, 9: mint, 11: script_data_hash,
    // 13: collateral, 14: required_signers
    let mut field_count = 3u64; // inputs + outputs + fee
    if ttl.is_some() {
        field_count += 1;
    }
    if !certificates.is_empty() {
        field_count += 1;
    }
    if !withdrawals.is_empty() {
        field_count += 1;
    }
    if auxiliary_data.is_some() {
        field_count += 1;
    }
    if !mint.is_empty() {
        field_count += 1;
    }
    if script_data_hash.is_some() {
        field_count += 1;
    }
    if !collateral_inputs.is_empty() {
        field_count += 1;
    }
    if !required_signers.is_empty() {
        field_count += 1;
    }
    if !reference_inputs.is_empty() {
        field_count += 1;
    }
    if !votes.is_empty() {
        field_count += 1;
    }
    if !proposals.is_empty() {
        field_count += 1;
    }
    field_count += [
        rare.collateral_return.is_some(),
        rare.total_collateral.is_some(),
        rare.invalid_before.is_some(),
        rare.current_treasury_value.is_some(),
        donation.is_some(),
    ]
    .into_iter()
    .map(u64::from)
    .sum::<u64>();
    field_count += dijkstra.as_ref().map_or(0, Vec::len) as u64;
    enc.map(field_count)?;

    // Field 0: inputs — `Set TxIn`
    enc.u32(0)?;
    write_tx_in_set(enc.writer_mut(), inputs);

    // Field 13: collateral inputs (optional) — `Set TxIn`
    if !collateral_inputs.is_empty() {
        enc.u32(13)?;
        write_tx_in_set(enc.writer_mut(), collateral_inputs);
    }

    // Field 18: reference inputs (CIP-31, optional) — `Set TxIn`
    if !reference_inputs.is_empty() {
        enc.u32(18)?;
        write_tx_in_set(enc.writer_mut(), reference_inputs);
    }

    // Field 1: outputs (post-Alonzo format)
    //
    // Outputs without inline datum or script ref use the legacy array format:
    //   [address, value]
    // Outputs with inline datum and/or script ref use the Babbage+ map format:
    //   {0: address, 1: value, ?2: datum_option, ?3: script_ref}
    enc.u32(1)?;
    let mut encoded_outputs = Vec::with_capacity(outputs.len());
    for output in outputs {
        encoded_outputs.push(encode_output(output)?);
    }
    write_var_len_list(enc.writer_mut(), &encoded_outputs);

    // Field 16: collateral return, field 17: total collateral (optional)
    if let Some(output) = &rare.collateral_return {
        enc.u32(16)?;
        enc.writer_mut().extend_from_slice(&encode_output(output)?);
    }
    if let Some(lovelace) = rare.total_collateral {
        enc.u32(17)?;
        enc.u64(lovelace)?;
    }

    // Field 2: fee
    enc.u32(2)?;
    enc.u64(fee)?;

    // Field 3: ttl (optional)
    if let Some(ttl_val) = ttl {
        enc.u32(3)?;
        enc.u64(ttl_val)?;
    }

    // Field 4: certificates (optional) — `OSet TxCert`
    if !certificates.is_empty() {
        enc.u32(4)?;
        write_tagged_set(enc.writer_mut(), &ordered_set(certificates));
    }

    // Field 5: withdrawals (optional)
    if !withdrawals.is_empty() {
        enc.u32(5)?;
        // `Map AccountAddress Coin`: keys ascend in `AccountAddress` order
        // (network, then script before key credentials), not raw-byte order.
        let mut ordered: Vec<&(Vec<u8>, u64)> = withdrawals.iter().collect();
        ordered.sort_by(|a, b| {
            dugite_primitives::redeemer_order::cmp_reward_account_ledger(&a.0, &b.0)
        });
        // `encodeMap`: with a length up to 23 entries, without one above.
        let long = ordered.len() > 23;
        if long {
            enc.begin_map()?;
        } else {
            enc.map(ordered.len() as u64)?;
        }
        for (reward_addr, amount) in ordered {
            enc.bytes(reward_addr)?;
            enc.u64(*amount)?;
        }
        if long {
            enc.end()?;
        }
    }

    // Field 8: the first valid slot (optional)
    if let Some(slot) = rare.invalid_before {
        enc.u32(8)?;
        enc.u64(slot)?;
    }

    // Field 14: required signers (optional) — `Set (KeyHash Guard)`
    if !required_signers.is_empty() {
        enc.u32(14)?;
        let signers: Vec<Vec<u8>> = ledger_set(required_signers)
            .iter()
            .map(|h| match dijkstra {
                // A guard is a credential, here `[0, key hash]`.
                Some(_) => [&[0x82, 0][..], &cbor_bytes(h)].concat(),
                None => cbor_bytes(h),
            })
            .collect();
        write_tagged_set(enc.writer_mut(), &signers);
    }

    // Field 9: mint (optional) — map { policy_id: { asset_name: quantity } }
    if !mint.is_empty() {
        enc.u32(9)?;
        let mut policies = std::collections::BTreeMap::new();
        for (policy, assets) in mint {
            let assets = assets
                .iter()
                .map(|(name, quantity)| (AssetName(name.clone()), *quantity));
            policies.insert(Hash28::try_from(policy.as_slice())?, assets.collect());
        }
        enc.writer_mut()
            .extend_from_slice(&dugite_serialization::encode_mint(&policies));
    }

    // Field 11: script_data_hash (optional — present when Plutus scripts are used)
    if let Some(hash) = script_data_hash {
        enc.u32(11)?;
        enc.bytes(hash.as_bytes())?;
    }

    // Field 7: auxiliary data hash (optional)
    if let Some(aux_data) = auxiliary_data {
        let aux_hash = dugite_primitives::hash::blake2b_256(aux_data);
        enc.u32(7)?;
        enc.bytes(aux_hash.as_bytes())?;
    }

    // Field 19: voting procedures (Conway governance)
    if !votes.is_empty() {
        enc.u32(19)?;
        enc.writer_mut()
            .extend_from_slice(&vote_files::merge(votes)?);
    }

    // Field 20: proposal procedures (optional) — `OSet ProposalProcedure`
    if !proposals.is_empty() {
        enc.u32(20)?;
        write_tagged_set(enc.writer_mut(), &ordered_set(proposals));
    }

    // Field 21: current treasury value, field 22: treasury donation (optional)
    for (key, lovelace) in [(21, rare.current_treasury_value), (22, donation)] {
        if let Some(lovelace) = lovelace {
            enc.u32(key)?;
            enc.u64(lovelace)?;
        }
    }

    // Fields 23, 25, 26 and 27: what only Dijkstra has
    for (key, value) in dijkstra.into_iter().flatten() {
        enc.u64(key)?;
        enc.writer_mut().extend_from_slice(&value);
    }

    Ok(buf)
}

/// Mint entry: (policy_id_bytes, Vec<(asset_name_bytes, quantity)>)
type MintEntry = (Vec<u8>, Vec<(Vec<u8>, i64)>);

/// Parse mint arguments into grouped policy -> [(asset_name, quantity)] structure.
/// Format: "policy_id.asset_name_hex+quantity" or "policy_id.asset_name_hex-quantity" (for burn)
fn parse_mint_args(mint_args: &[String]) -> Result<Vec<MintEntry>> {
    use std::collections::BTreeMap;
    let mut policy_map: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, i64>> = BTreeMap::new();

    for arg in mint_args {
        if let Some(assets) = parse_cardano_mint(arg)? {
            for (policy, name, quantity) in assets {
                let sum = policy_map
                    .entry(policy)
                    .or_default()
                    .entry(name)
                    .or_insert(0);
                *sum = sum
                    .checked_add(quantity)
                    .with_context(|| format!("the mint quantities of '{arg}' are too large"))?;
            }
            continue;
        }
        // Split on '+' or find '-' for negative quantities
        let (policy_asset, qty_str, sign) = if let Some(idx) = arg.rfind('+') {
            (&arg[..idx], &arg[idx + 1..], 1i64)
        } else if let Some(idx) = arg.rfind('-') {
            // Make sure '-' is not in the policy_id part (hex chars)
            if idx > 0 {
                (&arg[..idx], &arg[idx + 1..], -1i64)
            } else {
                bail!("Invalid mint format: '{arg}'. Expected policy_id.asset_name+quantity");
            }
        } else {
            bail!("Invalid mint format: '{arg}'. Expected policy_id.asset_name+quantity");
        };

        let qty: i64 = qty_str
            .trim()
            .parse::<i64>()
            .map_err(|e| anyhow::anyhow!("Invalid mint quantity '{qty_str}': {e}"))?
            * sign;

        // Split policy_asset on '.'
        let (policy_hex, asset_hex) = if let Some(dot_idx) = policy_asset.find('.') {
            (&policy_asset[..dot_idx], &policy_asset[dot_idx + 1..])
        } else {
            (policy_asset, "")
        };

        let policy_bytes = hex::decode(policy_hex)
            .map_err(|e| anyhow::anyhow!("Invalid policy ID hex '{policy_hex}': {e}"))?;
        let asset_bytes = if asset_hex.is_empty() {
            vec![]
        } else {
            hex::decode(asset_hex)
                .map_err(|e| anyhow::anyhow!("Invalid asset name hex '{asset_hex}': {e}"))?
        };

        if policy_bytes.len() != 28 || asset_bytes.len() > 32 {
            bail!("Invalid mint '{arg}': a policy ID has 28 bytes, an asset name at most 32");
        }

        let sum = policy_map
            .entry(policy_bytes)
            .or_default()
            .entry(asset_bytes)
            .or_insert(0);
        *sum = sum
            .checked_add(qty)
            .with_context(|| format!("the mint quantities of '{policy_asset}' are too large"))?;
    }

    // As cardano-cli, without the assets of quantity 0.
    let mut entries = Vec::new();
    for (policy, mut assets) in policy_map {
        assets.retain(|_, quantity| *quantity != 0);
        if assets.is_empty() {
            bail!(
                "--mint: every quantity of the policy {} is or adds up to 0",
                hex::encode(policy)
            );
        }
        entries.push((policy, assets.into_iter().collect()));
    }
    Ok(entries)
}

/// The value as cardano-cli reads it: `5 policy_id.asset_name + -3 policy_id.asset_name`, with a
/// quantity first. None for dugite-cli's own form, which starts with the policy ID.
///
/// The grammar is that of cardano-api's `parseValueExpr`: terms with a `+` between them, each with
/// at most one `-` in front, which can have spaces behind it, but not before the first term. An
/// amount without an asset is lovelace, which has to add up to 0.
#[allow(clippy::type_complexity)]
fn parse_cardano_mint(arg: &str) -> Result<Option<Vec<(Vec<u8>, Vec<u8>, i64)>>> {
    // `isSpace` of Haskell
    let space = |c: char| c.is_whitespace() && !matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}');
    // `-`, the digits and what is behind them
    let quantity_first = |term: &str| {
        let (sign, term) = match term.strip_prefix('-') {
            Some(term) => ("-", term.trim_start_matches(space)),
            None => ("", term),
        };
        let digits = term.len() - term.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        (digits > 0).then(|| {
            (
                format!("{sign}{}", &term[..digits]),
                term[digits..].to_string(),
            )
        })
    };
    match quantity_first(arg) {
        Some((_, rest)) if rest.is_empty() || rest.starts_with(space) => {}
        // 56 digits before a `+` are a policy ID
        Some((digits, rest)) if rest.starts_with('+') && digits.len() != 56 => {}
        _ => return Ok(None),
    }
    let mut assets = Vec::new();
    let mut lovelace = 0i128;
    for (place, term) in arg.split('+').enumerate() {
        let term = match place {
            0 => term,
            _ => term.trim_start_matches(space),
        };
        let (quantity, rest) = quantity_first(term)
            .filter(|(_, rest)| rest.is_empty() || rest.starts_with(space))
            .with_context(|| format!("Invalid amount '{term}' in the mint '{arg}'"))?;
        let quantity: i64 = quantity
            .parse()
            .with_context(|| format!("Invalid mint quantity '{quantity}'"))?;
        let asset = rest.trim_matches(space);
        if asset.is_empty() || asset == "lovelace" {
            lovelace += i128::from(quantity);
            continue;
        }
        let (policy, name) = asset.split_once('.').unwrap_or((asset, ""));
        let policy =
            hex::decode(policy).with_context(|| format!("Invalid policy ID '{policy}'"))?;
        let name = hex::decode(name).with_context(|| format!("Invalid asset name '{name}'"))?;
        if policy.len() != 28 || name.len() > 32 {
            bail!("Invalid mint '{term}': a policy ID has 28 bytes, an asset name at most 32");
        }
        assets.push((policy, name, quantity));
    }
    if lovelace != 0 {
        bail!("--mint '{arg}': lovelace cannot be minted");
    }
    Ok(Some(assets))
}

/// Parse a cardano-cli JSON native script into our NativeScript type.
///
/// Supported JSON "type" values:
/// - "sig" / "ScriptPubkey": requires a key hash
/// - "all" / "ScriptAll": requires all sub-scripts
/// - "any" / "ScriptAny": requires any sub-script
/// - "atLeast" / "ScriptNOfK": requires N of K sub-scripts
/// - "after" / "InvalidBefore": valid after slot
/// - "before" / "InvalidHereafter": valid before slot
///
/// Called by `script_file`, the one reader of script files.
pub(crate) fn parse_json_native_script(
    json: &Json,
) -> Result<dugite_primitives::transaction::NativeScript> {
    use dugite_primitives::transaction::NativeScript;

    let Some(Json::String(script_type)) = field(json, "type") else {
        bail!("Native script missing 'type' field");
    };

    match script_type.as_str() {
        "sig" | "ScriptPubkey" => {
            let Some(Json::String(key_hash_hex)) = field(json, "keyHash") else {
                bail!("sig script missing 'keyHash'");
            };
            let key_hash_bytes = hex::decode(key_hash_hex)
                .map_err(|e| anyhow::anyhow!("Invalid keyHash hex: {e}"))?;
            if key_hash_bytes.len() != 28 {
                bail!("keyHash must be 28 bytes, got {}", key_hash_bytes.len());
            }
            // Pad 28-byte key hash to Hash32 (our internal representation)
            let h28 = Hash28::try_from(key_hash_bytes.as_slice())
                .map_err(|_| anyhow::anyhow!("Failed to convert key hash to Hash28"))?;
            Ok(NativeScript::ScriptPubkey(h28.to_hash32_padded()))
        }
        "all" | "ScriptAll" => {
            let scripts = parse_json_script_list(json)?;
            Ok(NativeScript::ScriptAll(scripts))
        }
        "any" | "ScriptAny" => {
            let scripts = parse_json_script_list(json)?;
            Ok(NativeScript::ScriptAny(scripts))
        }
        "atLeast" | "ScriptNOfK" => {
            let required = integer_field::<i64>(json, "required")?;
            let scripts = parse_json_script_list(json)?;
            if required > scripts.len() as i64 {
                bail!(
                    "atLeast script requires {required} of {} scripts",
                    scripts.len()
                );
            }
            Ok(NativeScript::ScriptNOfK(required, scripts))
        }
        "after" | "InvalidBefore" => {
            let slot = integer_field::<u64>(json, "slot")?;
            Ok(NativeScript::InvalidBefore(
                dugite_primitives::time::SlotNo(slot),
            ))
        }
        "before" | "InvalidHereafter" => {
            let slot = integer_field::<u64>(json, "slot")?;
            Ok(NativeScript::InvalidHereafter(
                dugite_primitives::time::SlotNo(slot),
            ))
        }
        _ => bail!("Unknown native script type: '{script_type}'"),
    }
}

fn parse_json_script_list(
    json: &Json,
) -> Result<Vec<dugite_primitives::transaction::NativeScript>> {
    let Some(Json::Array(scripts_arr)) = field(json, "scripts") else {
        bail!("Script missing 'scripts' array");
    };
    scripts_arr
        .iter()
        .map(parse_json_native_script)
        .collect::<Result<Vec<_>>>()
}

fn field<'a>(json: &'a Json, name: &str) -> Option<&'a Json> {
    match json {
        Json::Object(fields) => fields.get(name),
        _ => None,
    }
}

/// An integer in any notation: `5`, `5.0` and `0.5e1` are the same number.
fn integer_field<T: TryFrom<num_bigint::BigInt>>(json: &Json, name: &str) -> Result<T> {
    let Some(Json::Number(literal)) = field(json, name) else {
        bail!("Native script without a number '{name}'");
    };
    T::try_from(script_data::integer(literal)?)
        .map_err(|_| anyhow::anyhow!("'{name}' is out of range: {literal}"))
}

// ─── Plutus script witness support ─────────────────────────────────────────

/// Plutus language version extracted from a text-envelope `type` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlutusVersion {
    V1,
    V2,
    V3,
}

impl PlutusVersion {
    /// The tag that stands for the language in a script hash and in a reference script.
    pub(crate) fn tag(self) -> u8 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
            Self::V3 => 3,
        }
    }
}

/// All the information needed to build the witness of one use of a Plutus script.
#[derive(Debug, Clone)]
pub(crate) struct ScriptWitness {
    /// Language version of the script.
    pub(crate) version: PlutusVersion,
    /// Raw flat-encoded script bytes (the `cborHex` payload from the text envelope
    /// is itself CBOR-wrapped bytes; we store the inner bytes here). `None` if the script is in an
    /// output: then only its language counts.
    pub(crate) script_bytes: Option<Vec<u8>>,
    /// CBOR encoding of the datum `PlutusData` for this input. `None` if the output has it inline,
    /// or has none: the witness set then has none either.
    pub(crate) datum_cbor: Option<Vec<u8>>,
    /// CBOR encoding of the redeemer `PlutusData` for this input.
    pub(crate) redeemer_data_cbor: Vec<u8>,
    /// Execution units budget.
    pub(crate) ex_units: ExUnits,
    /// What the script stands behind.
    pub(super) purpose: Purpose,
    /// Its position in the body. For an input that is the input `Set`
    /// (ascending, duplicates dropped), not the command line.
    pub(crate) redeemer_index: u32,
}

/// Parse a `--tx-in-execution-units` string: `mem,steps`, or in parentheses `(steps,mem)`, which
/// is the form of cardano-cli, with the other order.
pub(crate) fn parse_execution_units(s: &str) -> Result<ExUnits> {
    let cardano = s.trim().strip_prefix('(').and_then(|s| s.strip_suffix(')'));
    let (first, second) = cardano.unwrap_or(s).split_once(',').ok_or_else(|| {
        anyhow::anyhow!("Invalid execution units '{s}'. Expected mem,steps or (steps,mem)")
    })?;
    let (mem_str, steps_str) = match cardano {
        Some(_) => (second, first),
        None => (first, second),
    };
    let mem = whole_number(mem_str)
        .map_err(|e| anyhow::anyhow!("Invalid mem in execution units '{s}': {e}"))?;
    let steps = whole_number(steps_str)
        .map_err(|e| anyhow::anyhow!("Invalid steps in execution units '{s}': {e}"))?;
    Ok(ExUnits { mem, steps })
}

/// The value of CBOR that `script_data` has written.
fn decode_script_data(cbor: &[u8]) -> PlutusData {
    dugite_serialization::decode_plutus_data_cbor(cbor).expect("script data that we have encoded")
}

/// The redeemers term (key 5), in the Conway map form `{ [tag, index] => [data, ex_units] }`,
/// ascending by tag and index. The data keeps the bytes that `script_data` gave it: re-encoding them
/// would lose cardano-cli's lists without a length. Shared by [`build_plutus_witness_set_cbor`]
/// and [`compute_script_data_hash_offline`], so that the hash is over the bytes that are sent.
fn conway_redeemers_term(witnesses: &[ScriptWitness]) -> Vec<u8> {
    let mut sorted: Vec<&ScriptWitness> = witnesses.iter().collect();
    sorted.sort_by_key(|w| (w.purpose, w.redeemer_index));
    // `encodeMap` of cardano-ledger-binary: a length up to 23 entries, none above
    let open_ended = sorted.len() > 23;
    let mut buf = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut buf);
    if open_ended {
        enc.begin_map().expect("infallible");
    } else {
        enc.map(sorted.len() as u64).expect("infallible");
    }
    for w in sorted {
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2)
            .and_then(|e| e.u8(w.purpose as u8))
            .and_then(|e| e.u32(w.redeemer_index))
            .and_then(|e| e.array(2))
            .expect("infallible");
        buf.extend_from_slice(&w.redeemer_data_cbor);
        minicbor::Encoder::new(&mut buf)
            .array(2)
            .and_then(|e| e.u64(w.ex_units.mem))
            .and_then(|e| e.u64(w.ex_units.steps))
            .expect("infallible");
    }
    if open_ended {
        buf.push(0xff);
    }
    buf
}

/// Encode the datums witness term (key 4) as the ledger writes `TxDats`: those of the witnesses and
/// those that the outputs only have the hash of.
///
/// cardano-ledger rev 95b369053fd3,
/// `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/TxWits.hs` L313-314:
/// `encCBOR = encodeWithSetTag . Map.elems . unTxDatsRaw`, a `Map` keyed by
/// the datum hash, so the datums are ascending by Blake2b-256 of their bytes,
/// a datum given twice appears once, and `encodeWithSetTag` (L793-798) puts
/// `tag(258)` before the list at PV >= 9. The script-integrity hash is taken
/// over these same bytes.
fn conway_datums_term(witnesses: &[ScriptWitness], embedded: &[Vec<u8>]) -> Vec<u8> {
    let datums: std::collections::BTreeMap<Hash32, &[u8]> = witnesses
        .iter()
        .filter_map(|w| w.datum_cbor.as_deref())
        .chain(embedded.iter().map(Vec::as_slice))
        .map(|datum| (dugite_primitives::hash::blake2b_256(datum), datum))
        .collect();
    let elems: Vec<Vec<u8>> = datums.values().map(|d| d.to_vec()).collect();
    let mut buf = Vec::new();
    write_tagged_set(&mut buf, &elems);
    buf
}

/// Compute the `script_data_hash` (tx body field 11) for a set of Plutus
/// witnesses, from the cost models of the protocol parameters.
///
/// Delegates the preimage assembly to the canonical
/// [`dugite_serialization::compute_script_data_hash`] rather than hand-rolling
/// it, so byte-exact fixes (era-gated empty-redeemers sentinel, empty-datums
/// omission, language-views layout) stay in one place (#884); the node's
/// Phase-1 check calls the same function. The redeemers term is Conway **map**
/// form (era-correct; the legacy array form is hard-rejected from PV12 —
/// #885) and byte-matches key 5 of the witness set built by
/// [`build_plutus_witness_set_cbor`].
///
/// The language views cover exactly the languages the witnesses use, as
/// cardano-ledger rev 95b369053fd3 does: `mkScriptIntegrity`
/// (`Alonzo/Tx.hs` L466-476) maps `getLanguageView pp` over the languages
/// used, and `getLanguageView` (`Alonzo/PParams.hs` L554-571) writes PlutusV1
/// under the double-serialised key with the cost model as an indefinite list
/// inside a byte string, PlutusV2 and V3 under the plain language tag with a
/// definite list. A used language with no cost model in the parameters is an
/// error here: the ledger would hash a null for it, and the node could not
/// run the script.
///
/// Returns `Ok(None)` when there are neither Plutus scripts nor `embedded` datums.
pub(crate) fn compute_script_data_hash_offline(
    witnesses: &[ScriptWitness],
    embedded: &[Vec<u8>],
    cost_models: &dugite_primitives::transaction::CostModels,
) -> Result<Option<Hash32>> {
    if witnesses.is_empty() && embedded.is_empty() {
        return Ok(None);
    }

    let used = |v: PlutusVersion| witnesses.iter().any(|w| w.version == v);
    let (has_v1, has_v2, has_v3) = (
        used(PlutusVersion::V1),
        used(PlutusVersion::V2),
        used(PlutusVersion::V3),
    );
    for (has, name, model) in [
        (has_v1, "PlutusV1", &cost_models.plutus_v1),
        (has_v2, "PlutusV2", &cost_models.plutus_v2),
        (has_v3, "PlutusV3", &cost_models.plutus_v3),
    ] {
        if has && model.is_none() {
            bail!(
                "The transaction uses a {name} script but the protocol parameters have no \
                 {name} cost model"
            );
        }
    }

    // Redeemers: Conway map form, shared byte-for-byte with witness-set key 5.
    let redeemers_term = conway_redeemers_term(witnesses);

    // Datums: the tagged set of the raw datum bytes, shared with key 4.
    let datums_term = conway_datums_term(witnesses, embedded);
    // Decoded datums only serve to satisfy the "datums present" gate in
    // `compute_script_data_hash`; the raw `datums_term` bytes drive the hash so
    // the original datum encoding (and therefore each datum hash) is preserved.
    let plutus_data: Vec<PlutusData> = witnesses
        .iter()
        .filter_map(|w| w.datum_cbor.as_deref())
        .chain(embedded.iter().map(Vec::as_slice))
        .map(decode_script_data)
        .collect();

    Ok(Some(dugite_serialization::compute_script_data_hash(
        &[],
        &plutus_data,
        cost_models,
        has_v1,
        has_v2,
        has_v3,
        Some(&redeemers_term),
        (!plutus_data.is_empty()).then_some(datums_term.as_slice()),
        /*redeemers_map_form=*/ true,
    )))
}

/// The node's current protocol parameters, as JSON.
async fn fetch_protocol_params_json(
    socket: &std::path::Path,
    network: &NodeNetwork,
) -> Result<String> {
    let mut client = connect_and_acquire(socket, network).await?;
    let parameters = client
        .query_protocol_params()
        .await
        .map_err(|e| anyhow::anyhow!("Protocol params query failed: {e}"))?;
    client.release().await.ok();
    client.done().await.ok();
    Ok(parameters)
}

/// Build the script part of the witness set for inclusion in the signed transaction.
///
/// Returns the raw CBOR bytes of a witness-set *map* containing only the
/// keys of scripts (1 for native ones, 3/6/7 for Plutus, 4 for datums, 5 for redeemers).
/// The caller merges these with vkey witness key 0 when assembling the
/// final signed transaction.
pub(crate) fn build_plutus_witness_set_cbor(
    witnesses: &[ScriptWitness],
    native: &[Vec<u8>],
    embedded: &[Vec<u8>],
) -> Vec<u8> {
    // `Map ScriptHash` too: ascending by hash, each script once.
    let native_scripts: std::collections::BTreeMap<Hash28, &Vec<u8>> = native
        .iter()
        .map(|script| {
            (
                dugite_primitives::hash::blake2b_224_tagged(0, script),
                script,
            )
        })
        .collect();
    let native_scripts: Vec<Vec<u8>> = native_scripts.into_values().cloned().collect();

    // Scripts of one language, as `encodePlutus` writes them
    // (`TxWits.hs` L553-558): `encodeWithSetTag . encCBOR . map plutusBinary
    // . Map.elems` over the witness `Map ScriptHash`, so ascending by script
    // hash (Blake2b-224 of the language tag and the script bytes), a script
    // given twice appears once.
    let scripts = |version: PlutusVersion, tag: u8| -> Vec<Vec<u8>> {
        let by_hash: std::collections::BTreeMap<Hash28, &[u8]> = witnesses
            .iter()
            .filter(|w| w.version == version)
            .filter_map(|w| w.script_bytes.as_deref())
            .map(|script| {
                let hash = dugite_primitives::hash::blake2b_224_tagged(tag, script);
                (hash, script)
            })
            .collect();
        by_hash.values().map(|s| cbor_bytes(s)).collect()
    };
    let v1_scripts = scripts(PlutusVersion::V1, 1);
    let v2_scripts = scripts(PlutusVersion::V2, 2);
    let v3_scripts = scripts(PlutusVersion::V3, 3);

    let has_datums = !embedded.is_empty() || witnesses.iter().any(|w| w.datum_cbor.is_some());

    // Keys in the ledger's order (`TxWits.hs` L535-549): 1, 3, 6, 7, then
    // datums 4 and redeemers 5. What there is none of is left out.
    let key_count = usize::from(!native_scripts.is_empty())
        + usize::from(!witnesses.is_empty())
        + usize::from(has_datums)
        + usize::from(!v1_scripts.is_empty())
        + usize::from(!v2_scripts.is_empty())
        + usize::from(!v3_scripts.is_empty());

    let mut buf = Vec::new();
    {
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.map(key_count as u64).expect("infallible");
    }
    for (key, list) in [
        (1u32, &native_scripts),
        (3, &v1_scripts),
        (6, &v2_scripts),
        (7, &v3_scripts),
    ] {
        if !list.is_empty() {
            minicbor::Encoder::new(&mut buf)
                .u32(key)
                .expect("infallible");
            write_tagged_set(&mut buf, list);
        }
    }

    // Key 4: datums — shared with the script_data_hash preimage.
    if has_datums {
        minicbor::Encoder::new(&mut buf).u32(4).expect("infallible");
        buf.extend_from_slice(&conway_datums_term(witnesses, embedded));
    }

    // Key 5: redeemers — Conway **map** form `{ [tag, index] => [data, ex_units] }`
    // (era-correct; the legacy array form is hard-rejected from PV12, #885).
    // Shared byte-for-byte with the script_data_hash preimage (#884).
    if !witnesses.is_empty() {
        minicbor::Encoder::new(&mut buf).u32(5).expect("infallible");
        buf.extend_from_slice(&conway_redeemers_term(witnesses));
    }

    buf
}

/// With all six decimals. Not by way of a float, which has not the digits for every amount.
fn ada(lovelace: u64) -> String {
    format!("{}.{:06}", lovelace / 1_000_000, lovelace % 1_000_000)
}

/// What `transaction view` prints of a transaction body.
fn describe_body(body: &[u8]) -> Result<String> {
    let mut text = String::new();
    for (key, value) in entries(body)? {
        let mut decoder = minicbor::Decoder::new(value);
        match key {
            0 => describe_inputs(&mut text, "Inputs", value)?,
            1 => {
                let outputs = elements(value)?;
                writeln!(text, "Outputs ({}):", outputs.len())?;
                for (index, output) in outputs.into_iter().enumerate() {
                    writeln!(text, "  [{index}] {}", describe_output(output)?)?;
                }
            }
            2 => {
                let fee = decoder.u64()?;
                writeln!(text, "Fee: {fee} lovelace ({} ADA)", ada(fee))?;
            }
            3 => writeln!(text, "TTL: slot {}", decoder.u64()?)?,
            4 => writeln!(text, "Certificates: {}", elements(value)?.len())?,
            5 => writeln!(text, "Withdrawals: {}", pairs(value)?.len())?,
            7 => writeln!(
                text,
                "Auxiliary data hash: {}",
                hex::encode(decoder.bytes()?)
            )?,
            8 => writeln!(text, "Valid from: slot {}", decoder.u64()?)?,
            9 => {
                let policies = pairs(value)?;
                writeln!(text, "Mint ({} policies):", policies.len())?;
                for (policy, assets) in policies {
                    let policy = hex::encode(minicbor::Decoder::new(policy).bytes()?);
                    for (name, quantity) in pairs(assets)? {
                        let name = hex::encode(minicbor::Decoder::new(name).bytes()?);
                        let quantity = minicbor::Decoder::new(quantity).i64()?;
                        writeln!(text, "  {policy}.{name} {quantity:+}")?;
                    }
                }
            }
            11 => writeln!(text, "Script data hash: {}", hex::encode(decoder.bytes()?))?,
            13 => describe_inputs(&mut text, "Collateral inputs", value)?,
            14 => {
                let signers = elements(value)?;
                writeln!(text, "Required signers ({}):", signers.len())?;
                for signer in signers {
                    // In Dijkstra a credential, `[0, key hash]` or `[1, script hash]`
                    let (kind, hash) = match elements(signer) {
                        Ok(parts) => match parts[..] {
                            [[1], hash] => ("script ", hash),
                            [_, hash] => ("", hash),
                            _ => bail!("a guard has two parts"),
                        },
                        Err(_) => ("", signer),
                    };
                    let hash = minicbor::Decoder::new(hash).bytes()?;
                    writeln!(text, "  {kind}{}", hex::encode(hash))?;
                }
            }
            16 => writeln!(text, "Collateral return: {}", describe_output(value)?)?,
            17 => writeln!(text, "Total collateral: {} lovelace", decoder.u64()?)?,
            18 => describe_inputs(&mut text, "Reference inputs", value)?,
            SUB_TRANSACTIONS => {
                let subs = elements(value)?;
                writeln!(text, "Sub-transactions ({}):", subs.len())?;
                for sub in subs {
                    let body = elements(sub)?;
                    let body = body.first().context("a sub-transaction has no body")?;
                    let id = dugite_primitives::hash::blake2b_256(body);
                    writeln!(text, "  {id}")?;
                }
            }
            25 => writeln!(text, "Direct deposits: {}", pairs(value)?.len())?,
            _ => writeln!(text, "Field {key}: <present>")?,
        }
    }
    Ok(text)
}

fn describe_inputs(text: &mut String, title: &str, inputs: &[u8]) -> Result<()> {
    let inputs = elements(inputs)?;
    writeln!(text, "{title} ({}):", inputs.len())?;
    for input in inputs {
        let [hash, index] = elements(input)?[..] else {
            bail!("an input has two parts");
        };
        let hash = hex::encode(minicbor::Decoder::new(hash).bytes()?);
        writeln!(text, "  {hash}#{}", minicbor::Decoder::new(index).u64()?)?;
    }
    Ok(())
}

/// `{0: address, 1: value, ..}`, or `[address, value, ..]` as before Babbage.
fn describe_output(output: &[u8]) -> Result<String> {
    use minicbor::data::Type;
    let is_list = |value: &[u8]| -> Result<bool> {
        let kind = minicbor::Decoder::new(value).datatype()?;
        Ok(matches!(kind, Type::Array | Type::ArrayIndef))
    };
    let (address, value) = if is_list(output)? {
        let parts = elements(output)?;
        (parts.first().copied(), parts.get(1).copied())
    } else {
        let parts = entries(output)?;
        let part = |key| {
            parts
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, value)| *value)
        };
        (part(0), part(1))
    };
    let address = address.context("an output has no address")?;
    let value = value.context("an output has no value")?;
    // `lovelace`, or `[lovelace, assets]`
    let (coin, tokens) = if is_list(value)? {
        let coin = elements(value)?.first().copied();
        (coin.context("a value has no lovelace")?, " + tokens")
    } else {
        (value, "")
    };
    let lovelace = minicbor::Decoder::new(coin).u64()?;
    let address = hex::encode(minicbor::Decoder::new(address).bytes()?);
    Ok(format!(
        "{lovelace} lovelace ({} ADA){tokens}\n      addr: {}",
        ada(lovelace),
        &address[..address.len().min(40)]
    ))
}

/// The certificate in a text envelope file: one list, with nothing after it.
fn load_certificate_cbor(path: &std::path::Path) -> Result<Vec<u8>> {
    let cbor = super::cert_view::read_certificate_envelope(path)?;
    elements(&cbor).with_context(|| format!("no certificate in {}", path.display()))?;
    Ok(cbor)
}

/// Parse a withdrawal string "stake_address+amount"
fn parse_withdrawal(s: &str) -> Result<(Vec<u8>, u64)> {
    let parts: Vec<&str> = s.split('+').collect();
    if parts.len() != 2 {
        bail!("Invalid withdrawal format: '{s}'. Expected stake_address+amount");
    }
    let address = StakeAddress::parse(parts[0]).context("--withdrawal")?;
    let amount: u64 = parts[1].trim().parse()?;
    Ok((address.to_bytes(), amount))
}

// ─── Fee estimation ────────────────────────────────────────────────────────

/// The least lovelace that `output` can have: the ledger's `setMinCoinTxOut`, `(160 + size of the
/// output) * coins_per_utxo_byte`. The lovelace is part of the output, so of its size.
pub(super) fn min_lovelace(output: &ParsedTxOutput, coins_per_utxo_byte: u64) -> Result<u64> {
    let mut output = output.clone();
    loop {
        let size = 160 + encode_output(&output)?.len() as u64;
        let min = size
            .checked_mul(coins_per_utxo_byte)
            .context("the minimum lovelace is too large")?;
        if min == output.lovelace {
            return Ok(min);
        }
        output.lovelace = min;
    }
}

// ─── Build command implementation ──────────────────────────────────────────

/// What the node knows about `inputs` and about what the transaction registers.
async fn query_ledger(
    tx_era: TxEra,
    socket: &std::path::Path,
    network: &NodeNetwork,
    inputs: &[(Hash32, u32)],
    unbalanced: &Unbalanced,
) -> Result<balance::Ledger> {
    let mut client = connect_and_acquire(socket, network).await?;
    let era = client
        .query_era()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to query the current era: {e}"))?;
    if era != u32::from(tx_era.index()) {
        bail!(
            "the transaction is for the {} era ({}), and the node is in era {era}",
            tx_era.name(),
            tx_era.index()
        );
    }
    let inputs: Vec<(Vec<u8>, u32)> = inputs
        .iter()
        .map(|(hash, index)| (hash.as_bytes().to_vec(), *index))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let utxo = client
        .query_utxo_by_txin(&inputs)
        .await
        .map_err(|e| anyhow::anyhow!("UTxO query failed: {e}"))?;
    let parameters = client
        .query_protocol_params()
        .await
        .map_err(|e| anyhow::anyhow!("Protocol params query failed: {e}"))?;
    let mut ledger = balance::Ledger {
        // A node in any other era was refused above, on the same acquired state.
        utxo: super::utxo_reply::decode_utxo_reply(&utxo, tx_era.index())?,
        parameters: Parameters::parse(&parameters).context("the node's protocol parameters")?,
        pools: Default::default(),
        deposits: Default::default(),
    };
    if unbalanced.registers_a_pool() {
        let pools = client
            .query_stake_pools()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to query the stake pools: {e}"))?;
        ledger.pools = balance::read_pools(&pools)?;
    }
    for credential in unbalanced.deregistered() {
        let is_script = matches!(credential, Credential::Script(_));
        let deposits = client
            .query_stake_deleg_deposits(is_script, credential.to_hash().as_bytes())
            .await
            .map_err(|e| anyhow::anyhow!("Failed to query the stake deposits: {e}"))?;
        ledger.deposits.extend(balance::read_deposits(&deposits)?);
    }
    client.release().await.ok();
    client.done().await.ok();
    Ok(ledger)
}

/// `transaction build` and, with `raw`, `transaction build-raw`.
///
/// With a fee the outputs are written as they were given. `build` without `--fee` asks the node
/// for the inputs and calculates the fee and the change (see [`balance`]).
async fn cmd_build(args: BuildArgs, raw: bool, era: TxEra) -> Result<()> {
    let BuildArgs {
        scripts,
        tx_outs,
        change_address,
        fee: explicit_fee,
        invalid_before,
        ttl,
        json_metadata_no_schema: _,
        json_metadata_detailed_schema,
        metadata_json_file,
        metadata_cbor_file,
        tx_in_collateral,
        tx_out_return_collateral,
        tx_total_collateral,
        script_valid,
        script_invalid,
        required_signer,
        required_signer_hash,
        auxiliary_script_file,
        current_treasury_value,
        treasury_donation,
        read_only_tx_in_reference,
        protocol_params_file,
        signed_sub_tx_file,
        direct_deposit,
        account_balance_interval,
        starting_account_balance_interval,
        out_canonical_cbor,
        out_file,
        socket,
        network,
        calculate_plutus_script_cost,
    } = args;

    if calculate_plutus_script_cost.is_some() {
        bail!(
            "--calculate-plutus-script-cost is not supported: dugite-cli does not compute script \
             costs yet, and a node does not compute them for a client. No file was written. \
             Build the transaction without this option and use `cardano-cli conway transaction \
             calculate-plutus-script-cost` on it."
        );
    }

    let foreign: &[(&str, bool)] = match era {
        TxEra::Conway => &[
            ("--signed-sub-tx-file", !signed_sub_tx_file.is_empty()),
            ("--direct-deposit", !direct_deposit.is_empty()),
            (
                "--account-balance-interval",
                !account_balance_interval.is_empty(),
            ),
            (
                "--starting-account-balance-interval",
                !starting_account_balance_interval.is_empty(),
            ),
        ],
        // The transaction does not say it: a node finds out when it runs the scripts.
        TxEra::Dijkstra => &[
            ("--script-valid", script_valid),
            ("--script-invalid", script_invalid),
        ],
    };
    if let Some((option, _)) = foreign.iter().find(|(_, given)| *given) {
        bail!("a {} transaction has no {option}", era.name());
    }

    let ScriptOptions {
        tx_ins,
        mints,
        certificates: certificate_files,
        withdrawals: withdrawal_args,
        votes: vote_files,
        proposals: proposal_files,
    } = scripts;
    if tx_ins.is_empty() {
        bail!("At least one --tx-in is required");
    }
    // In auto-balance mode (no explicit fee, socket-path given) the user may
    // omit --tx-out entirely when all funds are being swept to --change-address.
    // `build-raw` writes a body without outputs, as cardano-cli does; the manual
    // mode of `build` requires one.
    let socket_path = if raw { socket.option() } else { socket.known() };
    let auto_balance_mode = explicit_fee.is_none() && socket_path.is_some();
    if tx_outs.0.is_empty() && !auto_balance_mode && !raw {
        bail!("At least one --tx-out is required");
    }

    if let Some(address) = &change_address {
        payment_address("--change-address", address)?;
    }

    let inputs: Vec<(Hash32, u32)> = tx_ins
        .iter()
        .map(|tx_in| parse_tx_input(&tx_in.text))
        .collect::<Result<_>>()?;
    let (mut outputs, mut embedded_datums) = (Vec::new(), Vec::new());
    for out in &tx_outs.0 {
        let (output, embedded) = read_output(out)?;
        outputs.push(output);
        embedded_datums.extend(embedded);
    }
    let rare = RareFields {
        collateral_return: tx_out_return_collateral
            .map(|output| parse_tx_output(&output).context("--tx-out-return-collateral"))
            .transpose()?,
        total_collateral: tx_total_collateral,
        invalid_before,
        current_treasury_value,
        treasury_donation,
        dijkstra: match era {
            TxEra::Conway => None,
            TxEra::Dijkstra => Some(DijkstraFields::new(
                &signed_sub_tx_file,
                &direct_deposit,
                &account_balance_interval,
                &starting_account_balance_interval,
            )?),
        },
    };

    let collateral_inputs: Vec<(Hash32, u32)> = tx_in_collateral
        .iter()
        .map(|s| parse_tx_input(s))
        .collect::<Result<_>>()?;

    let mut reference_inputs: Vec<(Hash32, u32)> = read_only_tx_in_reference
        .iter()
        .map(|s| parse_tx_input(s))
        .collect::<Result<_>>()?;

    let mut required_signers: Vec<Vec<u8>> = required_signer_hash
        .iter()
        .map(|hash| key_file::parse_hash28(hash, None, "--required-signer-hash"))
        .collect::<Result<_>>()?;
    for file in &required_signer {
        required_signers.push(key_file::read_required_signer(file)?.as_bytes().to_vec());
    }

    let mint_texts: Vec<String> = mints.iter().map(|mint| mint.text.clone()).collect();
    let parsed_mint = parse_mint_args(&mint_texts)?;

    let certificates: Vec<Vec<u8>> = certificate_files
        .iter()
        .map(|file| match era {
            TxEra::Conway => load_certificate_cbor(Path::new(&file.text)),
            TxEra::Dijkstra => sub_transaction::dijkstra_certificate(Path::new(&file.text)),
        })
        .collect::<Result<_>>()?;

    // `Map AccountAddress Coin`: of an account that is given twice the last amount counts.
    let given: Vec<(Vec<u8>, u64)> = withdrawal_args
        .iter()
        .map(|withdrawal| parse_withdrawal(&withdrawal.text))
        .collect::<Result<_>>()?;
    let accounts: Vec<Vec<u8>> = given.iter().map(|(account, _)| account.clone()).collect();
    let mut withdrawals: Vec<(Vec<u8>, u64)> = given
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>()
        .into_iter()
        .collect();
    withdrawals
        .sort_by(|a, b| dugite_primitives::redeemer_order::cmp_reward_account_ledger(&a.0, &b.0));

    let votes: Vec<Vec<u8>> = vote_files
        .iter()
        .map(|file| vote_files::read(Path::new(&file.text)))
        .collect::<Result<_>>()?;

    let proposals: Vec<Vec<u8>> = proposal_files
        .iter()
        .map(|file| load_proposal_file(Path::new(&file.text)))
        .collect::<Result<_>>()?;

    // ── Scripts ─────────────────────────────────────────────────────────────
    let mut witnesses = ScriptWitnesses::default();
    witnesses.add_inputs(&tx_ins, &inputs, &ledger_set(&inputs))?;
    let policies: Vec<Vec<u8>> = parsed_mint
        .iter()
        .map(|(policy, _)| policy.clone())
        .collect();
    witnesses.add_mints(&mints, &policies)?;
    witnesses.add_items(
        Purpose::Certificate,
        &certificate_files,
        &certificates,
        &ordered_set(&certificates),
    )?;
    let in_order: Vec<Vec<u8>> = withdrawals
        .iter()
        .map(|(account, _)| account.clone())
        .collect();
    witnesses.add_withdrawals(&withdrawal_args, &accounts, &in_order)?;
    witnesses.add_votes(&vote_files, &vote_files::first_voters(&votes)?)?;
    witnesses.add_items(
        Purpose::Proposal,
        &proposal_files,
        &proposals,
        &ordered_set(&proposals),
    )?;
    let with_scripts = !witnesses.is_empty();
    reference_inputs.append(&mut witnesses.reference_inputs);

    // Compute the script_data_hash (tx body field 11) for all Plutus witnesses.
    // This is None when there are neither script witnesses nor datums. The cost models come
    // from `--protocol-params-file`, else from the node; cardano-cli refuses
    // to build a Plutus transaction with neither.
    let script_data_hash = if witnesses.plutus.is_empty() && embedded_datums.is_empty() {
        None
    } else {
        let (parameters, source) = if let Some(file) = &protocol_params_file {
            let text = std::fs::read_to_string(file).map_err(|e| {
                anyhow::anyhow!(
                    "Cannot read --protocol-params-file '{}': {e}",
                    file.display()
                )
            })?;
            (text, file.display().to_string())
        } else if let Some(sock) = &socket_path {
            let text = fetch_protocol_params_json(sock, &network).await?;
            (text, "the node's protocol parameters".to_string())
        } else {
            bail!(
                "Transaction uses Plutus scripts but no protocol parameters were provided. \
                 Protocol parameters are required to compute the script integrity hash \
                 (script_data_hash) from the cost models: pass --protocol-params-file, or \
                 --socket-path to take them from the node."
            );
        };
        compute_script_data_hash_offline(
            &witnesses.plutus,
            &embedded_datums,
            &cost_models::from_parameters(&parameters).context(source)?,
        )?
    };

    // Metadata files, read and merged as cardano-cli's `readTxMetadata`
    // does, then wrapped as Alonzo-era auxiliary data (`#6.259({0: md})`).
    let metadata_schema = if json_metadata_detailed_schema {
        tx_metadata::JsonSchema::Detailed
    } else {
        tx_metadata::JsonSchema::NoSchema
    };
    let metadata_files: Vec<tx_metadata::MetadataFileArg> = metadata_json_file
        .into_iter()
        .chain(metadata_cbor_file)
        .collect();
    let mut auxiliary_scripts = Vec::new();
    for file in &auxiliary_script_file {
        match Script::read(file)? {
            Script::Native(cbor) => auxiliary_scripts.push(cbor),
            // cardano-cli 11.7 leaves it out and says nothing.
            Script::Plutus(..) => eprintln!(
                "Warning: '{}' has a Plutus script, which is not written to the auxiliary data.",
                file.display()
            ),
        }
    }
    let auxiliary_data =
        tx_metadata::build_auxiliary_data(metadata_schema, &metadata_files, &auxiliary_scripts)?;

    // ── Determine the effective fee ─────────────────────────────────────────

    let body = |outputs: &[ParsedTxOutput], fee: u64| {
        build_tx_body_cbor(
            &inputs,
            outputs,
            fee,
            ttl,
            &certificates,
            &withdrawals,
            auxiliary_data.as_deref(),
            &collateral_inputs,
            &required_signers,
            &parsed_mint,
            script_data_hash.as_ref(),
            &reference_inputs,
            &votes,
            &proposals,
            &rare,
        )
    };

    let fee = if let Some(fee) = explicit_fee {
        if change_address.is_some() {
            bail!(
                "--change-address is for the fee and the change that `build` calculates. With --fee \
                 give the change as the last --tx-out"
            );
        }
        fee
    } else if let Some(socket) = &socket_path {
        let change_address = change_address
            .as_deref()
            .context("--change-address is required when --fee is not given")?;
        if with_scripts || !embedded_datums.is_empty() {
            bail!(
                "a script or an embedded datum is not supported yet when `build` calculates the \
                 fee and the change: give the fee with --fee. With a Plutus script give \
                 --tx-total-collateral and --tx-out-return-collateral too, or the whole \
                 collateral inputs are lost if the script fails"
            );
        }
        // As in cardano-cli: the ledger would ignore them, but they have to stay unspent.
        if !collateral_inputs.is_empty() {
            bail!("the transaction has collateral inputs, but no Plutus script");
        }
        let unbalanced = Unbalanced::new(era, &body(&outputs, 0)?, inputs.len())?;
        let ledger =
            query_ledger(era, socket, &network, &unbalanced.all_inputs(), &unbalanced).await?;
        let (fee, change) = unbalanced.balance(
            &ledger,
            change_address,
            &outputs,
            auxiliary_data.as_deref(),
            |change, fee| {
                let with_change: Vec<_> = outputs.iter().chain(change).cloned().collect();
                body(&with_change, fee)
            },
        )?;
        outputs.extend(change);
        println!("Estimated transaction fee: {fee} Lovelace");
        fee
    } else {
        bail!(
            "--fee is required, but for `build` with --socket-path or CARDANO_NODE_SOCKET_PATH, \
             which calculates the fee"
        )
    };

    // ── Build the final tx body ─────────────────────────────────────────────

    let tx_body_cbor = body(&outputs, fee)?;

    let witness_set =
        build_plutus_witness_set_cbor(&witnesses.plutus, &witnesses.native, &embedded_datums);
    let mut file = TxFile::new(era, tx_body_cbor, &witness_set, auxiliary_data)?;
    file.set_valid(!script_invalid);
    if out_canonical_cbor {
        file.write_canonical(&out_file)?;
    } else {
        file.write(&out_file)?;
    }
    println!("Transaction body written to: {}", out_file.display());
    // `build` of cardano-cli adds both by itself, its `build-raw` says nothing.
    let limited = rare.collateral_return.is_some() || rare.total_collateral.is_some();
    if !raw && !collateral_inputs.is_empty() && !limited {
        eprintln!(
            "Warning: without --tx-total-collateral and --tx-out-return-collateral the whole \
             collateral inputs are lost if a Plutus script fails."
        );
    }

    Ok(())
}

impl TransactionCmd {
    /// `era` is that of a transaction that is built. The other commands take it from the file.
    pub(crate) fn run(self, era: TxEra) -> Result<()> {
        match self.command {
            // cmd_build is async (it may connect to the node for auto-balance),
            // so we drive it with a single-threaded tokio runtime here.
            TxSubcommand::Build(args) => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(cmd_build(args, false, era))
            }
            TxSubcommand::BuildRaw(args) => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(cmd_build(args, true, era))
            }
            TxSubcommand::Sign {
                tx_body_file,
                signing_key_file,
                out_file,
            } => {
                let mut tx = TxFile::read(&tx_body_file)?;
                let tx_hash = dugite_crypto::signing::hash_transaction(&tx.body);
                for path in &signing_key_file {
                    let (_, sk) = key_file::read_signing_key(
                        path,
                        key_file::SIGNING_TYPES,
                        key_file::SIGNING_TEXT,
                    )?;
                    let vk = sk.verification_key();
                    let signature = sk.sign(tx_hash.as_bytes());
                    tx.signatures.push((vk.to_bytes().to_vec(), signature));
                }
                tx.write(&out_file)?;
                println!("Signed transaction written to: {}", out_file.display());
                println!("Transaction hash: {tx_hash}");
                Ok(())
            }
            TxSubcommand::Submit {
                tx_file,
                socket,
                network,
            } => {
                let file = Envelope::read(&tx_file)?;
                let tx_hash = dugite_crypto::signing::hash_transaction(&file.transaction()?.body);
                if file.is_body() {
                    bail!(
                        "{} has only the body of a transaction: sign it first",
                        tx_file.display()
                    );
                }
                let tx_cbor = file.submission()?;

                // Submit via N2C socket
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(async {
                    let magic = network.magic()?;
                    let mut client = dugite_network::N2CClient::connect(&socket.path()?, magic)
                        .await
                        .map_err(|e| anyhow::anyhow!("Cannot connect to node socket: {e}"))?;

                    // Submit the transaction
                    client
                        .submit_tx(&tx_cbor)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?;

                    println!("Transaction successfully submitted.");
                    println!("Transaction ID: {tx_hash}");
                    Ok::<(), anyhow::Error>(())
                })?;

                Ok(())
            }
            TxSubcommand::Txid { tx_file } => {
                let body = TxFile::read(&tx_file)?.body;
                println!("{}", dugite_crypto::signing::hash_transaction(&body));
                Ok(())
            }
            TxSubcommand::CalculateMinFee {
                tx_body_file,
                witness_count,
                byron_witness_count,
                reference_script_size,
                protocol_params_file,
                output_json: _,
                output_text,
                output_yaml,
                out_file,
                tx_in_count: _,
                tx_out_count: _,
                mainnet: _,
                testnet_magic: _,
            } => {
                let rules = Parameters::read(&protocol_params_file)?.fee_rules()?;
                let content = std::fs::read_to_string(&tx_body_file)?;
                let envelope: serde_json::Value = serde_json::from_str(&content)?;
                super::min_fee::check_type(envelope["type"].as_str())
                    .with_context(|| tx_body_file.display().to_string())?;
                let part = |name: &str| envelope[name].as_str().map(hex::decode).transpose();
                let body = part("cborHex")?.context("Missing cborHex in tx body file")?;
                let fee = Measured::new(
                    &body,
                    part("plutusWitnessesCborHex")?.as_deref(),
                    part("auxiliaryDataCborHex")?.as_deref(),
                )
                .with_context(|| format!("no transaction in {}", tx_body_file.display()))?
                .min_fee(
                    &rules,
                    witness_count,
                    byron_witness_count,
                    reference_script_size,
                )?;
                let text = if output_text {
                    format!("{fee} Lovelace")
                } else if output_yaml {
                    format!("fee: {fee}\n")
                } else {
                    format!("{{\n    \"fee\": {fee}\n}}")
                };
                match out_file {
                    Some(path) => std::fs::write(path, text)?,
                    None => println!("{text}"),
                }
                Ok(())
            }
            TxSubcommand::CalculateMinRequiredUtxo {
                protocol_params_file,
                tx_out,
            } => {
                let [out] = &tx_out.0[..] else {
                    bail!("give one --tx-out");
                };
                let coins_per_utxo_byte =
                    Parameters::read(&protocol_params_file)?.coins_per_utxo_byte()?;
                let (output, _) = read_output(out)?;
                // cardano-cli takes no Byron address here.
                shelley_payment_address("--tx-out", &output.address)?;
                println!("Coin {}", min_lovelace(&output, coins_per_utxo_byte)?);
                Ok(())
            }
            TxSubcommand::View { tx_file } => {
                let file = Envelope::read(&tx_file)?;
                let body = file.transaction()?.body;
                let description = describe_body(&body)
                    .with_context(|| format!("no transaction in {}", tx_file.display()))?;
                println!("Type: {}", file.kind);
                println!("CBOR size: {} bytes", file.cbor.len());
                println!(
                    "Transaction hash: {}",
                    dugite_crypto::signing::hash_transaction(&body)
                );
                print!("{description}");
                Ok(())
            }
            TxSubcommand::Witness {
                tx_body_file,
                signing_key_file,
                out_file,
            } => {
                let tx = TxFile::read(&tx_body_file)?;
                let hash = dugite_crypto::signing::hash_transaction(&tx.body);
                let hash_bytes = hash.to_vec();

                let (_, sk) = key_file::read_signing_key(
                    &signing_key_file,
                    key_file::SIGNING_TYPES,
                    key_file::SIGNING_TEXT,
                )?;
                let vk = sk.verification_key();
                let signature = sk.sign(&hash_bytes);

                // Witness CBOR: [vkey, signature]
                let mut witness_cbor = Vec::new();
                let mut enc = minicbor::Encoder::new(&mut witness_cbor);
                enc.array(2)?;
                enc.bytes(&vk.to_bytes())?;
                enc.bytes(&signature)?;

                write_envelope(
                    &out_file,
                    tx.era.witness_type(),
                    "Key Witness ShelleyEra",
                    &witness_cbor,
                )?;
                println!("Witness written to: {}", out_file.display());
                Ok(())
            }
            TxSubcommand::Assemble {
                tx_body_file,
                witness_file,
                out_file,
            } => {
                let mut tx = TxFile::read(&tx_body_file)?;
                for path in &witness_file {
                    tx.signatures.push(Envelope::read(path)?.signature(tx.era)?);
                }
                tx.write(&out_file)?;

                let hash = dugite_crypto::signing::hash_transaction(&tx.body);
                println!("Signed transaction assembled.");
                println!("Transaction ID: {hash}");
                println!("Output: {}", out_file.display());
                Ok(())
            }
            TxSubcommand::Policyid { script_file } => {
                println!("{}", Script::read_checked(&script_file)?.hash().to_hex());
                Ok(())
            }
            TxSubcommand::HashScriptData {
                script_data_cbor_file,
                script_data_file,
                script_data_value,
            } => {
                let cbor = match (script_data_cbor_file, script_data_file, script_data_value) {
                    (Some(path), None, None) => script_data::from_cbor_file(&path)?,
                    (None, Some(path), None) => script_data::from_json_file(&path)?,
                    (None, None, Some(value)) => script_data::from_value(&value)?,
                    _ => bail!("give the script data in one way"),
                };
                println!("{}", dugite_primitives::hash::blake2b_256(&cbor).to_hex());
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: &str = "addr_test1vq3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygswahgq5";

    #[test]
    fn test_parse_tx_input_valid() {
        let hash_hex = "a".repeat(64);
        let input = format!("{hash_hex}#0");
        let (hash, index) = parse_tx_input(&input).unwrap();
        assert_eq!(hash, Hash32::from_bytes([0xaa; 32]));
        assert_eq!(index, 0);
    }

    #[test]
    fn test_parse_tx_input_invalid_format() {
        assert!(parse_tx_input("invalid").is_err());
    }

    #[test]
    fn test_parse_tx_output_valid() {
        let output = parse_tx_output(&format!("{ADDRESS}+5000000")).unwrap();
        assert_eq!(output.address, ADDRESS);
        assert_eq!(output.lovelace, 5000000);
        assert!(output.tokens.is_empty());
    }

    #[test]
    fn test_parse_tx_output_with_tokens() {
        let policy = "a".repeat(56);
        let s = format!("{ADDRESS}+5000000+{policy}.deadbeef 100");
        let output = parse_tx_output(&s).unwrap();
        assert_eq!(output.address, ADDRESS);
        assert_eq!(output.lovelace, 5000000);
        assert_eq!(output.tokens.len(), 1);
        assert_eq!(output.tokens[0].0, policy);
        assert_eq!(output.tokens[0].1, "deadbeef");
        assert_eq!(output.tokens[0].2, 100);
    }

    /// A `-` takes a term off, as in cardano-cli. Only the sums have to be 0 or more.
    #[test]
    fn an_output_can_have_amounts_below_0_that_others_make_up_for() {
        let policy = "a1".repeat(28);
        let parse = |value: &str| {
            let text = format!("{ADDRESS}{}", value.replace('P', &policy));
            parse_tx_output(&text).map(|output| {
                let quantities = output.tokens.iter().map(|(_, _, quantity)| *quantity);
                (output.lovelace, quantities.collect::<Vec<_>>())
            })
        };
        for (value, expected) in [
            ("+9+-4", (5, vec![])),
            ("+9+ - 4 lovelace", (5, vec![])),
            ("+-4+9", (5, vec![])),
            (" - 4+9", (5, vec![])),
            ("-4+9", (5, vec![])),
            ("+9+-9", (0, vec![])),
            ("+9+3 P.61+-2 P.61", (9, vec![1])),
            ("+9+-2 P.61+3 P.61+1 P.62", (9, vec![1, 1])),
            ("+9+3 P.61+-3 P.61", (9, vec![0])),
            ("+18446744073709551615+1+-1", (u64::MAX, vec![])),
        ] {
            assert_eq!(parse(value).unwrap(), expected, "{value}");
        }
        for (value, reason) in [
            ("+9+-10", "the lovelace in"),
            ("+9+2 P.61+-3 P.61", "adds up to -1, which is below 0"),
            ("+9+-3 P.61", "adds up to -3, which is below 0"),
            ("+9+--4", "Invalid quantity"),
            ("+9+- -4", "Invalid quantity"),
            ("+9 - 4", "Invalid amount"),
            ("+9-4", "Invalid quantity"),
            ("+9+-P.61 3", "Invalid amount"),
            ("+18446744073709551615+1", "too large"),
        ] {
            let error = parse(value).unwrap_err().to_string();
            assert!(error.contains(reason), "{value}: {error}");
        }
    }

    #[test]
    fn test_parse_tx_output_invalid() {
        assert!(parse_tx_output("no_plus_sign").is_err());
    }

    /// `withdrawals` is a `Map AccountAddress Coin`: its keys go out in the
    /// ledger's order (network first, then script before key credential), not
    /// in the order the user listed them or in raw-byte order.
    #[test]
    fn withdrawals_are_written_in_account_address_order() {
        let acct = |header: u8, fill: u8| {
            let mut v = vec![header];
            v.extend_from_slice(&[fill; 28]);
            v
        };
        let given: Vec<(Vec<u8>, u64)> = vec![
            (acct(0xe1, 1), 1),
            (acct(0xf1, 2), 2),
            (acct(0xe0, 3), 3),
            (acct(0xf0, 4), 4),
        ];
        let body = build_tx_body_cbor(
            &[(Hash32::from_bytes([0xab; 32]), 0)],
            &[],
            200000,
            None,
            &[],
            &given,
            None,
            &[],
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            &RareFields::default(),
        )
        .unwrap();
        let mut dec = minicbor::Decoder::new(&body);
        let n = dec.map().unwrap().unwrap();
        for _ in 0..n {
            if dec.u32().unwrap() == 5 {
                let m = dec.map().unwrap().unwrap();
                let keys: Vec<Vec<u8>> = (0..m)
                    .map(|_| {
                        let k = dec.bytes().unwrap().to_vec();
                        dec.u64().unwrap();
                        k
                    })
                    .collect();
                assert_eq!(
                    keys,
                    vec![acct(0xf0, 4), acct(0xe0, 3), acct(0xf1, 2), acct(0xe1, 1)]
                );
                return;
            }
            dec.skip().unwrap();
        }
        panic!("no withdrawals field");
    }

    #[test]
    fn test_build_tx_body_cbor() {
        let inputs = vec![(Hash32::from_bytes([0xab; 32]), 0)];
        let outputs = vec![];
        let result = build_tx_body_cbor(
            &inputs,
            &outputs,
            200000,
            None,
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            &RareFields::default(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_build_tx_body_with_multi_asset() {
        let inputs = vec![(Hash32::from_bytes([0xab; 32]), 0)];
        let policy = "a".repeat(56);
        let outputs = vec![ParsedTxOutput {
            address: bech32::encode::<bech32::Bech32>(
                bech32::Hrp::parse("addr_test").unwrap(),
                &[0x00; 57],
            )
            .unwrap(),
            lovelace: 2_000_000,
            tokens: vec![(policy, "deadbeef".to_string(), 100)],
            datum: None,
            script_ref: None,
        }];
        let result = build_tx_body_cbor(
            &inputs,
            &outputs,
            200000,
            None,
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            &RareFields::default(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_build_tx_body_with_certificates() {
        let inputs = vec![(Hash32::from_bytes([0xab; 32]), 0)];
        let outputs = vec![];
        // A simple cert CBOR: [0, [0, bytes(28)]]
        let cert = vec![0x82, 0x00, 0x82, 0x00, 0x58, 0x1c];
        let certs = vec![cert];
        let result = build_tx_body_cbor(
            &inputs,
            &outputs,
            200000,
            None,
            &certs,
            &[],
            None,
            &[],
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            &RareFields::default(),
        );
        assert!(result.is_ok());
        let cbor = result.unwrap();
        // Should have 4 fields: inputs, outputs, fee, certificates
        let mut dec = minicbor::Decoder::new(&cbor);
        assert_eq!(dec.map().unwrap(), Some(4));
    }

    #[test]
    fn test_parse_withdrawal() {
        // Build a valid stake address for testing
        let key_hash = [0xab; 28];
        let mut addr_bytes = vec![0xe0u8]; // testnet reward addr
        addr_bytes.extend_from_slice(&key_hash);
        let addr = bech32::encode::<bech32::Bech32>(
            bech32::Hrp::parse("stake_test").unwrap(),
            &addr_bytes,
        )
        .unwrap();

        let input = format!("{addr}+1000000");
        let result = parse_withdrawal(&input);
        assert!(result.is_ok());
        let (decoded_addr, amount) = result.unwrap();
        assert_eq!(decoded_addr, addr_bytes);
        assert_eq!(amount, 1000000);
    }

    #[test]
    fn test_parse_withdrawal_invalid() {
        assert!(parse_withdrawal("no_plus").is_err());
    }

    #[test]
    fn test_parse_mint_args_single_mint() {
        let policy = "a".repeat(56); // 28-byte policy ID
        let args = vec![format!("{policy}.deadbeef+100")];
        let result = parse_mint_args(&args).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, hex::decode(&policy).unwrap());
        assert_eq!(result[0].1.len(), 1);
        assert_eq!(result[0].1[0].0, hex::decode("deadbeef").unwrap());
        assert_eq!(result[0].1[0].1, 100);
    }

    #[test]
    fn test_parse_mint_args_burn() {
        let policy = "b".repeat(56);
        let args = vec![format!("{policy}.cafe-50")];
        let result = parse_mint_args(&args).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].1[0].1, -50);
    }

    #[test]
    fn test_parse_mint_args_multiple_assets_same_policy() {
        let policy = "c".repeat(56);
        let args = vec![format!("{policy}.aabb+200"), format!("{policy}.ccdd+300")];
        let result = parse_mint_args(&args).unwrap();
        assert_eq!(result.len(), 1); // grouped under same policy
        assert_eq!(result[0].1.len(), 2);
        assert_eq!(result[0].1[0].1, 200);
        assert_eq!(result[0].1[1].1, 300);
    }

    #[test]
    fn test_parse_mint_args_no_asset_name() {
        let policy = "d".repeat(56);
        let args = vec![format!("{policy}+1000")];
        let result = parse_mint_args(&args).unwrap();
        assert_eq!(result.len(), 1);
        assert!(result[0].1[0].0.is_empty()); // empty asset name
        assert_eq!(result[0].1[0].1, 1000);
    }

    /// cardano-cli's grammar: one minus before a quantity, with or without spaces behind it, and
    /// no other place for a sign or for spaces before the first term.
    #[test]
    fn a_minus_can_stand_apart_from_the_quantity() {
        let (p, q) = ("a1".repeat(28), "b2".repeat(28));
        let mint = |text: &str| {
            let text = text.replace('P', &p).replace('Q', &q);
            let entries = parse_mint_args(std::slice::from_ref(&text)).ok()?;
            let quantities = entries.iter().flat_map(|(_, assets)| assets);
            Some(
                quantities
                    .map(|(_, quantity)| *quantity)
                    .collect::<Vec<_>>(),
            )
        };
        for (text, quantities) in [
            ("-5 P.61", vec![-5]),
            ("- 5 P.61", vec![-5]),
            ("-  5 P.61", vec![-5]),
            ("-\t5 P.61", vec![-5]),
            ("-\n5\nP.61", vec![-5]),
            ("5 P.61+- 2 Q.62", vec![5, -2]),
            ("5 P.61+ - 2 Q.62", vec![5, -2]),
            ("5 P.61 +\t-\t2\tQ.62 ", vec![5, -2]),
            ("5 P.61+0", vec![5]),
            ("0+5 P.61", vec![5]),
            ("5 P.61+3 lovelace+- 3", vec![5]),
        ] {
            assert_eq!(mint(text), Some(quantities), "{text:?}");
        }
        for text in [
            "- -5 P.61",
            "--5 P.61",
            "-P.61",
            "- P.61",
            "5 P.61 - 2 Q.62",
            "5 P.61 -2 Q.62",
            "5 P.61 - 2",
            "+5 P.61",
            "+ 5 P.61",
            "5 P.61++ 2 Q.62",
            "5 P.61+",
            " 5 P.61",
            " - 5 P.61",
            "- 5",
            "-5P.61",
        ] {
            assert_eq!(mint(text), None, "{text:?}");
        }
        // dugite-cli's own form, also with a policy ID that is all digits
        let digits = "12".repeat(28);
        for text in ["P.61-5", &format!("{digits}.61-5"), &format!("{digits}-5")] {
            assert_eq!(mint(text), Some(vec![-5]), "{text:?}");
        }
        assert_eq!(mint(&format!("{digits}+5")), Some(vec![5]));
    }

    #[test]
    fn test_parse_mint_args_invalid_format() {
        let args = vec!["noplusorminussign".to_string()];
        assert!(parse_mint_args(&args).is_err());
    }

    #[test]
    fn test_parse_mint_args_invalid_hex() {
        let args = vec!["gggg.aabb+100".to_string()];
        assert!(parse_mint_args(&args).is_err());
    }

    fn parse_native(
        json: &serde_json::Value,
    ) -> Result<dugite_primitives::transaction::NativeScript> {
        parse_json_native_script(&tx_metadata::parse_json(&json.to_string()).unwrap())
    }

    #[test]
    fn test_parse_json_native_script_sig() {
        let json = serde_json::json!({
            "type": "sig",
            "keyHash": "e09d36c79dec9bd1b3d9e152247701cd0bb860b5ebfd1de8ece6f3d3"
        });
        let script = parse_native(&json).unwrap();
        match script {
            dugite_primitives::transaction::NativeScript::ScriptPubkey(hash) => {
                let expected =
                    hex::decode("e09d36c79dec9bd1b3d9e152247701cd0bb860b5ebfd1de8ece6f3d3")
                        .unwrap();
                assert_eq!(&hash.as_ref()[..28], &expected[..]);
            }
            _ => panic!("Expected ScriptPubkey"),
        }
    }

    #[test]
    fn test_parse_json_native_script_all() {
        let json = serde_json::json!({
            "type": "all",
            "scripts": [
                { "type": "sig", "keyHash": "a".repeat(56) },
                { "type": "after", "slot": 1000 }
            ]
        });
        let script = parse_native(&json).unwrap();
        match &script {
            dugite_primitives::transaction::NativeScript::ScriptAll(scripts) => {
                assert_eq!(scripts.len(), 2);
            }
            _ => panic!("Expected ScriptAll"),
        }
    }

    #[test]
    fn test_parse_json_native_script_time_locks() {
        let json = serde_json::json!({ "type": "after", "slot": 500 });
        let script = parse_native(&json).unwrap();
        assert_eq!(
            script,
            dugite_primitives::transaction::NativeScript::InvalidBefore(
                dugite_primitives::time::SlotNo(500)
            )
        );

        let json = serde_json::json!({ "type": "before", "slot": 999 });
        let script = parse_native(&json).unwrap();
        assert_eq!(
            script,
            dugite_primitives::transaction::NativeScript::InvalidHereafter(
                dugite_primitives::time::SlotNo(999)
            )
        );
    }

    #[test]
    fn test_parse_json_native_script_at_least() {
        let json = serde_json::json!({
            "type": "atLeast",
            "required": 2,
            "scripts": [
                { "type": "sig", "keyHash": "a".repeat(56) },
                { "type": "sig", "keyHash": "b".repeat(56) },
                { "type": "sig", "keyHash": "c".repeat(56) }
            ]
        });
        let script = parse_native(&json).unwrap();
        match &script {
            dugite_primitives::transaction::NativeScript::ScriptNOfK(n, scripts) => {
                assert_eq!(*n, 2);
                assert_eq!(scripts.len(), 3);
            }
            _ => panic!("Expected ScriptNOfK"),
        }
    }

    #[test]
    fn test_parse_json_native_script_invalid() {
        let json = serde_json::json!({ "type": "unknown" });
        assert!(parse_native(&json).is_err());

        let json = serde_json::json!({ "no_type": true });
        assert!(parse_native(&json).is_err());
    }

    #[test]
    fn test_policyid_cbor_hash() {
        // A simple sig script — verify it matches cardano-cli output
        let json = serde_json::json!({
            "type": "sig",
            "keyHash": "e09d36c79dec9bd1b3d9e152247701cd0bb860b5ebfd1de8ece6f3d3"
        });
        let script = parse_native(&json).unwrap();
        let cbor = dugite_serialization::encode::encode_native_script(&script);

        // The CBOR should be: [0, h'e09d36c79dec9bd1b3d9e152247701cd0bb860b5ebfd1de8ece6f3d3']
        assert_eq!(cbor[0], 0x82); // array(2)
        assert_eq!(cbor[1], 0x00); // uint(0)
        assert_eq!(cbor[2], 0x58); // bytes(28) - 1-byte length prefix
        assert_eq!(cbor[3], 0x1c); // 28
        assert_eq!(cbor.len(), 4 + 28); // header + 28-byte hash

        // Script hash = blake2b_224(0x00 || cbor) — must include native script prefix tag
        let mut hash_input = vec![0x00];
        hash_input.extend_from_slice(&cbor);
        let hash = dugite_primitives::hash::blake2b_224(&hash_input);

        // Verified against cardano-cli 10.15.0:
        // cardano-cli hash script --script-file <(echo '{"type":"sig","keyHash":"e09d..."}')
        assert_eq!(
            hash.to_hex(),
            "9574ec47eece19ba26900b524f9945d69a28df4fb386522365bf342d"
        );
    }

    // ── Execution unit parsing tests ─────────────────────────────────────────

    #[test]
    fn test_parse_execution_units_valid() {
        let ex = parse_execution_units("1000000,500000000").unwrap();
        assert_eq!(ex.mem, 1_000_000);
        assert_eq!(ex.steps, 500_000_000);
    }

    #[test]
    fn test_parse_execution_units_with_spaces() {
        let ex = parse_execution_units("  200000 , 100000000 ").unwrap();
        assert_eq!(ex.mem, 200_000);
        assert_eq!(ex.steps, 100_000_000);
    }

    #[test]
    fn test_parse_execution_units_missing_comma() {
        assert!(parse_execution_units("1000000").is_err());
    }

    #[test]
    fn test_parse_execution_units_non_numeric() {
        assert!(parse_execution_units("abc,def").is_err());
    }

    // ── Script data hash computation tests ──────────────────────────────────

    fn test_cost_models() -> dugite_primitives::transaction::CostModels {
        dugite_primitives::transaction::CostModels {
            plutus_v1: Some(vec![7, 8]),
            plutus_v2: Some(vec![1, 2, 3]),
            plutus_v3: Some(vec![4, 5, 6]),
            ..Default::default()
        }
    }

    #[test]
    fn test_script_data_hash_none_for_empty_witnesses() {
        let hash = compute_script_data_hash_offline(&[], &[], &test_cost_models()).unwrap();
        assert!(hash.is_none(), "No witnesses → no script data hash");
    }

    fn spend_witness(version: PlutusVersion) -> ScriptWitness {
        ScriptWitness {
            version,
            script_bytes: Some(vec![0x01]),
            datum_cbor: Some(dugite_serialization::encode_plutus_data(
                &PlutusData::Integer(1i64.into()),
            )),
            redeemer_data_cbor: dugite_serialization::encode_plutus_data(&PlutusData::Integer(
                0i64.into(),
            )),
            ex_units: ExUnits { mem: 1, steps: 2 },
            purpose: Purpose::Spend,
            redeemer_index: 0,
        }
    }

    /// Order, map header and execution units are those of the encoder that the node uses. The
    /// witnesses come in descending order, 24 of them need a map without a length.
    #[test]
    fn redeemers_term_is_that_of_the_ledgers_encoder() {
        use dugite_primitives::transaction::{Redeemer, RedeemerTag};
        for count in [1u32, 23, 24, 300] {
            let mut witnesses = Vec::new();
            let mut redeemers = Vec::new();
            for index in (0..count).rev() {
                let data = PlutusData::Integer(i64::from(index).into());
                let ex_units = ExUnits {
                    mem: u64::from(index) * 1000,
                    steps: u64::MAX - u64::from(index),
                };
                witnesses.push(ScriptWitness {
                    redeemer_data_cbor: dugite_serialization::encode_plutus_data(&data),
                    ex_units,
                    redeemer_index: index,
                    ..spend_witness(PlutusVersion::V2)
                });
                redeemers.push(Redeemer {
                    tag: RedeemerTag::Spend,
                    index,
                    data,
                    ex_units,
                });
            }
            assert_eq!(
                conway_redeemers_term(&witnesses),
                dugite_serialization::encode_redeemers(&redeemers, true),
                "{count}"
            );
        }
    }

    /// Only the languages the transaction uses enter the hash, and V1 takes
    /// its legacy form: `{ h'00': h'9f0708ff' }` (double-serialised key, the
    /// cost model an indefinite list inside a byte string).
    #[test]
    fn test_script_data_hash_language_views_follow_languages_used() {
        let w = spend_witness(PlutusVersion::V1);
        let hash =
            compute_script_data_hash_offline(std::slice::from_ref(&w), &[], &test_cost_models())
                .unwrap()
                .unwrap();
        let mut preimage = conway_redeemers_term(&[w]);
        preimage.extend(conway_datums_term(&[spend_witness(PlutusVersion::V1)], &[]));
        preimage.extend_from_slice(&[0xa1, 0x41, 0x00, 0x44, 0x9f, 0x07, 0x08, 0xff]);
        assert_eq!(hash, dugite_primitives::hash::blake2b_256(&preimage));
    }

    #[test]
    fn test_script_data_hash_refuses_a_used_language_without_a_cost_model() {
        let w = spend_witness(PlutusVersion::V2);
        let mut cm = test_cost_models();
        cm.plutus_v2 = None;
        let err = compute_script_data_hash_offline(&[w], &[], &cm).unwrap_err();
        assert!(err.to_string().contains("PlutusV2 cost model"), "{err}");
    }

    #[test]
    fn test_script_data_hash_present_for_witness() {
        // A witness with an integer datum/redeemer must produce a hash
        let datum = PlutusData::Integer(num_bigint::BigInt::from(42i64));
        let redeemer = PlutusData::Integer(num_bigint::BigInt::from(0i64));
        let w = ScriptWitness {
            version: PlutusVersion::V2,
            script_bytes: Some(vec![0x01, 0x02, 0x03]),
            datum_cbor: Some(dugite_serialization::encode_plutus_data(&datum)),
            redeemer_data_cbor: dugite_serialization::encode_plutus_data(&redeemer),
            ex_units: ExUnits {
                mem: 1_000_000,
                steps: 500_000_000,
            },
            purpose: Purpose::Spend,
            redeemer_index: 0,
        };
        let hash = compute_script_data_hash_offline(&[w], &[], &test_cost_models()).unwrap();
        assert!(
            hash.is_some(),
            "One witness → script data hash must be Some"
        );
        // The hash must be exactly 32 bytes
        assert_eq!(hash.unwrap().as_bytes().len(), 32);
    }

    #[test]
    fn test_script_data_hash_is_deterministic() {
        let datum = PlutusData::Bytes(vec![0xca, 0xfe]);
        let redeemer = PlutusData::Constr(0, vec![]);
        let w = ScriptWitness {
            version: PlutusVersion::V1,
            script_bytes: Some(vec![0xde, 0xad]),
            datum_cbor: Some(dugite_serialization::encode_plutus_data(&datum)),
            redeemer_data_cbor: dugite_serialization::encode_plutus_data(&redeemer),
            ex_units: ExUnits {
                mem: 100,
                steps: 200,
            },
            purpose: Purpose::Spend,
            redeemer_index: 0,
        };
        let h1 =
            compute_script_data_hash_offline(std::slice::from_ref(&w), &[], &test_cost_models())
                .unwrap();
        let h2 =
            compute_script_data_hash_offline(std::slice::from_ref(&w), &[], &test_cost_models())
                .unwrap();
        assert_eq!(h1, h2, "Hash must be deterministic");
    }

    /// #884: the offline script_data_hash must byte-match the actual witness-set
    /// bytes — the ledger recomputes the hash from key 4 (datums) + key 5
    /// (redeemers) as they appear on the wire, so a divergence here would make
    /// every CLI-built Plutus tx fail with ScriptDataHashMismatch. This locks
    /// the two encoders (witness-set builder + hash preimage) together and
    /// pins the redeemers to Conway **map** form.
    #[test]
    fn test_offline_hash_matches_witness_set_bytes() {
        let datum = PlutusData::Constr(0, vec![PlutusData::Integer(7i64.into())]);
        let redeemer = PlutusData::Integer(num_bigint::BigInt::from(1i64));
        let mk = |v, i| ScriptWitness {
            version: v,
            script_bytes: Some(vec![0xaa, 0xbb]),
            datum_cbor: Some(dugite_serialization::encode_plutus_data(&datum)),
            redeemer_data_cbor: dugite_serialization::encode_plutus_data(&redeemer),
            ex_units: ExUnits {
                mem: 1234,
                steps: 5678,
            },
            purpose: Purpose::Spend,
            redeemer_index: i,
        };
        let witnesses = vec![mk(PlutusVersion::V3, 0), mk(PlutusVersion::V2, 1)];

        // Redeemers term (key 5) must be Conway map form: `a2` (map(2)) header.
        let redeemers_term = conway_redeemers_term(&witnesses);
        assert_eq!(
            redeemers_term[0], 0xa2,
            "Conway redeemers must be a map(2), got {:#x}",
            redeemers_term[0]
        );

        // Rebuild the preimage the ledger would hash: extract key 4 and key 5
        // values straight out of the witness-set CBOR the CLI emits, then append
        // the language views, and confirm the hash matches.
        let ws_cbor = build_plutus_witness_set_cbor(&witnesses, &[], &[]);
        let entries = super::super::min_fee::entries(&ws_cbor).expect("witness set must parse");
        let mut redeemers_from_ws = None;
        let mut datums_from_ws = None;
        for (key, value) in &entries {
            match key {
                4 => datums_from_ws = Some(value.to_vec()),
                5 => redeemers_from_ws = Some(value.to_vec()),
                _ => {}
            }
        }
        let redeemers_from_ws = redeemers_from_ws.expect("key 5 present");
        let datums_from_ws = datums_from_ws.expect("key 4 present");

        // The hash's redeemers/datums terms are exactly the witness-set bytes.
        assert_eq!(
            redeemers_from_ws, redeemers_term,
            "witness-set key 5 must equal the hash's redeemers term"
        );
        assert_eq!(
            datums_from_ws,
            conway_datums_term(&witnesses, &[]),
            "witness-set key 4 must equal the hash's datums term"
        );

        let mut preimage = Vec::new();
        preimage.extend_from_slice(&redeemers_from_ws);
        preimage.extend_from_slice(&datums_from_ws);
        // Language views of the V2 and V3 scripts used: {1: [1,2,3], 2: [4,5,6]}.
        preimage.extend_from_slice(&[
            0xa2, 0x01, 0x83, 0x01, 0x02, 0x03, 0x02, 0x83, 0x04, 0x05, 0x06,
        ]);
        let expected = dugite_primitives::hash::blake2b_256(&preimage);

        let actual = compute_script_data_hash_offline(&witnesses, &[], &test_cost_models())
            .unwrap()
            .expect("hash present");
        assert_eq!(
            actual.as_bytes(),
            expected.as_bytes(),
            "offline hash must equal blake2b(key5 || key4 || language views)"
        );
    }

    // ── Plutus witness set CBOR tests ────────────────────────────────────────

    #[test]
    fn test_build_plutus_witness_set_empty() {
        let cbor = build_plutus_witness_set_cbor(&[], &[], &[]);
        // Must be empty CBOR map: 0xa0
        assert_eq!(cbor, vec![0xa0]);
    }

    #[test]
    fn test_build_plutus_witness_set_v2_single() {
        let datum = PlutusData::Integer(num_bigint::BigInt::from(1i64));
        let redeemer = PlutusData::Integer(num_bigint::BigInt::from(0i64));
        let w = ScriptWitness {
            version: PlutusVersion::V2,
            script_bytes: Some(vec![0x01]),
            datum_cbor: Some(dugite_serialization::encode_plutus_data(&datum)),
            redeemer_data_cbor: dugite_serialization::encode_plutus_data(&redeemer),
            ex_units: ExUnits {
                mem: 1000,
                steps: 2000,
            },
            purpose: Purpose::Spend,
            redeemer_index: 0,
        };
        let cbor = build_plutus_witness_set_cbor(&[w], &[], &[]);

        // Must be a valid CBOR map with at least key 4 (datums), 5 (redeemers), 6 (v2 scripts)
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap() as usize;
        assert!(
            map_len >= 3,
            "Witness set must have at least 3 keys (datums, redeemers, v2 scripts)"
        );
    }

    #[test]
    fn test_tx_body_has_script_data_hash_field_when_script_present() {
        // Build a tx body with a script_data_hash and verify field 11 is present
        let hash = dugite_primitives::hash::Hash32::from_bytes([0xab; 32]);
        let inputs = vec![(Hash32::from_bytes([0x01; 32]), 0)];
        let outputs = vec![];
        let cbor = build_tx_body_cbor(
            &inputs,
            &outputs,
            200_000,
            None,
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            Some(&hash),
            &[],
            &[],
            &[],
            &RareFields::default(),
        )
        .unwrap();

        // Decode the map and look for key 11
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap() as usize;
        let mut found_key_11 = false;
        for _ in 0..map_len {
            let key = dec.u32().unwrap();
            if key == 11 {
                found_key_11 = true;
                // Value must be bytes(32)
                let hash_bytes = dec.bytes().unwrap();
                assert_eq!(hash_bytes.len(), 32);
                assert_eq!(hash_bytes, &[0xab; 32]);
            } else {
                dec.skip().unwrap();
            }
        }
        assert!(found_key_11, "Field 11 (script_data_hash) must be present");
    }

    #[test]
    fn test_build_tx_body_with_reference_inputs() {
        let inputs = vec![(Hash32::from_bytes([0xab; 32]), 0)];
        let ref_inputs = vec![(Hash32::from_bytes([0xcd; 32]), 1)];
        let cbor = build_tx_body_cbor(
            &inputs,
            &[],
            200_000,
            None,
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            None,
            &ref_inputs,
            &[],
            &[],
            &RareFields::default(),
        )
        .unwrap();

        // Decode CBOR map and verify field 18 (reference_inputs) is present
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap() as usize;
        let mut found_key_18 = false;
        for _ in 0..map_len {
            let key = dec.u32().unwrap();
            if key == 18 {
                found_key_18 = true;
                // Should be tag(258) wrapping an array
                let tag = dec.tag().unwrap();
                assert_eq!(tag.as_u64(), 258, "reference inputs must use tag 258 (set)");
                let arr_len = dec.array().unwrap().unwrap();
                assert_eq!(arr_len, 1, "expected 1 reference input");
                // Each input is [hash, index]
                let inner_len = dec.array().unwrap().unwrap();
                assert_eq!(inner_len, 2);
                let hash_bytes = dec.bytes().unwrap();
                assert_eq!(hash_bytes, &[0xcd; 32]);
                let idx = dec.u32().unwrap();
                assert_eq!(idx, 1);
            } else {
                dec.skip().unwrap();
            }
        }
        assert!(found_key_18, "field 18 (reference_inputs) must be present");
    }

    #[test]
    fn test_build_tx_body_with_inline_datum() {
        let inputs = vec![(Hash32::from_bytes([0xab; 32]), 0)];
        let addr =
            bech32::encode::<bech32::Bech32>(bech32::Hrp::parse("addr_test").unwrap(), &[0x00; 57])
                .unwrap();
        // Inline datum: PlutusData Integer(42) → CBOR encoding: 0x18 0x2a
        let datum_cbor = dugite_serialization::encode_plutus_data(&PlutusData::Integer(
            num_bigint::BigInt::from(42i64),
        ));
        let outputs = vec![ParsedTxOutput {
            address: addr,
            lovelace: 2_000_000,
            tokens: vec![],
            datum: Some(OutputDatum::Inline(datum_cbor.clone())),
            script_ref: None,
        }];
        let cbor = build_tx_body_cbor(
            &inputs,
            &outputs,
            200_000,
            None,
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            &RareFields::default(),
        )
        .unwrap();

        // Decode and verify the output uses map format with key 2 (inline datum)
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap() as usize;
        for _ in 0..map_len {
            let key = dec.u32().unwrap();
            if key == 1 {
                // outputs array
                let arr_len = dec.array().unwrap().unwrap();
                assert_eq!(arr_len, 1);
                // Output should be a map (not array) since it has inline datum
                let output_map_len = dec.map().unwrap().unwrap();
                assert_eq!(
                    output_map_len, 3,
                    "map format: keys 0 (addr), 1 (value), 2 (datum)"
                );
                // Key 0: address
                let k0 = dec.u32().unwrap();
                assert_eq!(k0, 0);
                dec.skip().unwrap(); // skip address bytes
                                     // Key 1: value
                let k1 = dec.u32().unwrap();
                assert_eq!(k1, 1);
                dec.skip().unwrap(); // skip value
                                     // Key 2: inline datum = [1, #6.24(datum_cbor)]
                let k2 = dec.u32().unwrap();
                assert_eq!(k2, 2);
                let datum_arr_len = dec.array().unwrap().unwrap();
                assert_eq!(datum_arr_len, 2);
                let datum_tag = dec.u64().unwrap();
                assert_eq!(datum_tag, 1, "1 = inline datum option");
                let tag = dec.tag().unwrap();
                assert_eq!(tag.as_u64(), 24, "must be CBOR tag 24 for encoded CBOR");
                let inner_bytes = dec.bytes().unwrap();
                assert_eq!(inner_bytes, datum_cbor.as_slice());
            } else {
                dec.skip().unwrap();
            }
        }
    }

    #[test]
    fn test_build_tx_body_with_script_ref() {
        let inputs = vec![(Hash32::from_bytes([0xab; 32]), 0)];
        let addr =
            bech32::encode::<bech32::Bech32>(bech32::Hrp::parse("addr_test").unwrap(), &[0x00; 57])
                .unwrap();
        let script_bytes = vec![0x01, 0x02, 0x03, 0x04]; // dummy script
        let outputs = vec![ParsedTxOutput {
            address: addr,
            lovelace: 5_000_000,
            tokens: vec![],
            datum: None,
            script_ref: Some(Script::Plutus(PlutusVersion::V2, script_bytes.clone())),
        }];
        let cbor = build_tx_body_cbor(
            &inputs,
            &outputs,
            200_000,
            None,
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            &RareFields::default(),
        )
        .unwrap();

        // Decode and verify the output uses map format with key 3 (script_ref)
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap() as usize;
        for _ in 0..map_len {
            let key = dec.u32().unwrap();
            if key == 1 {
                let arr_len = dec.array().unwrap().unwrap();
                assert_eq!(arr_len, 1);
                let output_map_len = dec.map().unwrap().unwrap();
                assert_eq!(output_map_len, 3, "map format: keys 0, 1, 3");
                // Key 0: address
                let k0 = dec.u32().unwrap();
                assert_eq!(k0, 0);
                dec.skip().unwrap();
                // Key 1: value
                let k1 = dec.u32().unwrap();
                assert_eq!(k1, 1);
                dec.skip().unwrap();
                // Key 3: script_ref = #6.24([type, script_bytes])
                let k3 = dec.u32().unwrap();
                assert_eq!(k3, 3);
                let tag = dec.tag().unwrap();
                assert_eq!(tag.as_u64(), 24, "script_ref must be wrapped in tag 24");
                let ref_bytes = dec.bytes().unwrap();
                // Decode the inner [type, script_bytes]
                let mut inner_dec = minicbor::Decoder::new(ref_bytes);
                let inner_arr_len = inner_dec.array().unwrap().unwrap();
                assert_eq!(inner_arr_len, 2);
                let script_type = inner_dec.u64().unwrap();
                assert_eq!(script_type, 2, "PlutusV2 = type 2");
                let decoded_script = inner_dec.bytes().unwrap();
                assert_eq!(decoded_script, script_bytes.as_slice());
            } else {
                dec.skip().unwrap();
            }
        }
    }

    #[test]
    fn test_build_tx_body_with_tokens_and_inline_datum() {
        // Multi-asset output with inline datum should use map format with
        // value encoded as [lovelace, multiasset_map] under key 1
        let inputs = vec![(Hash32::from_bytes([0xab; 32]), 0)];
        let addr =
            bech32::encode::<bech32::Bech32>(bech32::Hrp::parse("addr_test").unwrap(), &[0x00; 57])
                .unwrap();
        let policy = "a".repeat(56);
        let datum_cbor = dugite_serialization::encode_plutus_data(&PlutusData::Integer(
            num_bigint::BigInt::from(99i64),
        ));
        let outputs = vec![ParsedTxOutput {
            address: addr,
            lovelace: 3_000_000,
            tokens: vec![(policy, "cafe".to_string(), 500)],
            datum: Some(OutputDatum::Inline(datum_cbor)),
            script_ref: None,
        }];
        let cbor = build_tx_body_cbor(
            &inputs,
            &outputs,
            200_000,
            None,
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            &RareFields::default(),
        )
        .unwrap();

        // Decode and verify the output uses map format
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap() as usize;
        for _ in 0..map_len {
            let key = dec.u32().unwrap();
            if key == 1 {
                let arr_len = dec.array().unwrap().unwrap();
                assert_eq!(arr_len, 1);
                let output_map_len = dec.map().unwrap().unwrap();
                assert_eq!(output_map_len, 3, "keys: 0=addr, 1=value, 2=datum");
                // Key 0: address
                assert_eq!(dec.u32().unwrap(), 0);
                dec.skip().unwrap();
                // Key 1: value (should be [lovelace, multiasset_map])
                assert_eq!(dec.u32().unwrap(), 1);
                let val_arr = dec.array().unwrap().unwrap();
                assert_eq!(val_arr, 2, "value must be [lovelace, multiasset]");
                let lovelace = dec.u64().unwrap();
                assert_eq!(lovelace, 3_000_000);
                dec.skip().unwrap(); // skip multiasset map
                                     // Key 2: inline datum
                assert_eq!(dec.u32().unwrap(), 2);
                dec.skip().unwrap();
            } else {
                dec.skip().unwrap();
            }
        }
    }

    #[test]
    fn test_build_tx_body_all_new_fields() {
        // Combined test: reference inputs + inline datum + script ref
        let inputs = vec![(Hash32::from_bytes([0xab; 32]), 0)];
        let ref_inputs = vec![(Hash32::from_bytes([0xef; 32]), 2)];
        let addr =
            bech32::encode::<bech32::Bech32>(bech32::Hrp::parse("addr_test").unwrap(), &[0x00; 57])
                .unwrap();
        let datum_cbor =
            dugite_serialization::encode_plutus_data(&PlutusData::Bytes(vec![0xde, 0xad]));
        let outputs = vec![ParsedTxOutput {
            address: addr,
            lovelace: 10_000_000,
            tokens: vec![],
            datum: Some(OutputDatum::Inline(datum_cbor)),
            script_ref: Some(Script::Plutus(PlutusVersion::V3, vec![0xff; 16])),
        }];
        let cbor = build_tx_body_cbor(
            &inputs,
            &outputs,
            300_000,
            Some(1_000_000),
            &[],
            &[],
            None,
            &[],
            &[],
            &[],
            None,
            &ref_inputs,
            &[],
            &[],
            &RareFields::default(),
        )
        .unwrap();

        // Count fields: inputs(0) + outputs(1) + fee(2) + ttl(3) + ref_inputs(18) = 5
        let mut dec = minicbor::Decoder::new(&cbor);
        let map_len = dec.map().unwrap().unwrap() as usize;
        assert_eq!(map_len, 5);

        // Walk the map and verify both 18 and output map format
        let mut keys = Vec::new();
        for _ in 0..map_len {
            let key = dec.u32().unwrap();
            keys.push(key);
            dec.skip().unwrap();
        }
        assert!(keys.contains(&0), "must have inputs");
        assert!(keys.contains(&1), "must have outputs");
        assert!(keys.contains(&2), "must have fee");
        assert!(keys.contains(&3), "must have ttl");
        assert!(keys.contains(&18), "must have reference_inputs");
    }

    // ── parse_execution_units: edge cases not yet covered ────────────────────

    #[test]
    fn test_parse_execution_units_zero_values() {
        let eu = parse_execution_units("0,0").unwrap();
        assert_eq!(eu.mem, 0);
        assert_eq!(eu.steps, 0);
    }

    #[test]
    fn test_parse_execution_units_empty_steps() {
        // Trailing comma with empty steps must fail
        assert!(parse_execution_units("1000000,").is_err());
    }

    // ── parse_tx_input: boundary cases ──────────────────────────────────────

    #[test]
    fn test_parse_tx_input_max_index() {
        let hash_hex = "ab".repeat(32);
        let input = format!("{hash_hex}#4294967295"); // u32::MAX
        let (_, index) = parse_tx_input(&input).unwrap();
        assert_eq!(index, u32::MAX);
    }

    #[test]
    fn test_parse_tx_input_wrong_hash_length() {
        // 31 bytes (62 hex chars) must be rejected
        let short_hash = "ab".repeat(31);
        assert!(parse_tx_input(&format!("{short_hash}#0")).is_err());
    }

    #[test]
    fn test_parse_tx_input_non_hex_hash() {
        let non_hex = "zz".repeat(32);
        assert!(parse_tx_input(&format!("{non_hex}#0")).is_err());
    }

    // ── parse_tx_output: policy length validation ─────────────────────────────

    #[test]
    fn test_parse_tx_output_short_policy_rejected() {
        // Policy ID must be exactly 56 hex chars (28 bytes)
        let short_policy = "aabb"; // only 4 chars
        let s = format!("{ADDRESS}+5000000+{short_policy}.deadbeef 100");
        assert!(parse_tx_output(&s).is_err());
    }
}
