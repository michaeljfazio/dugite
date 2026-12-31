//! `governance action`: the proposals of the ledger, with the options of cardano-cli 12.0.0.0
//! (`EraBased/Governance/Actions/Option.hs`).
//!
//! dugite-cli had names of its own for some options and commands. They still work, are not in the
//! help, and [`old_names`] tells which name to use.

use super::choices::{self, Choice, Chosen, Form};
use super::credential::ResolvedCredential;
use super::governance::{anchor_cbor, old_names, url, Renamed};
use super::hash::check_url;
use super::key_file::{self, parse_hash28, parse_hash32};
use super::pool_args::{margin, Margin};
use super::pparams_update::{self, ParameterOptions};
use super::stake_address_info::StakeAddress;
use super::transaction::{cbor_bytes, digits, write_tagged_set, write_var_len_map};
use super::tx_file::TxEra;
use super::tx_outs::take;
use super::vote_files::{self, PROPOSAL};
use super::{friendly, tx_view};
use anyhow::{bail, ensure, Context, Result};
use clap::builder::ArgAction;
use clap::error::ErrorKind;
use clap::{Arg, ArgGroup, ArgMatches, Args, Command, FromArgMatches, Subcommand};
use dugite_serialization::encode_uint;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Subcommand, Debug)]
pub(super) enum ActionCommand {
    /// Create an info action
    CreateInfo(Proposal),
    /// Create a no confidence action
    CreateNoConfidence {
        #[command(flatten)]
        proposal: Proposal,
        #[command(flatten)]
        previous: Previous,
    },
    /// Create a new constitution action
    CreateConstitution {
        #[command(flatten)]
        proposal: Proposal,
        #[command(flatten)]
        previous: Previous,
        /// URL of the constitution
        #[arg(long, value_name = "TEXT", value_parser = url)]
        constitution_url: String,
        /// Hash of the constitution
        #[arg(long, value_name = "HASH")]
        constitution_hash: String,
        /// Download the constitution from its URL and check the hash
        #[arg(long)]
        check_constitution_hash: bool,
        /// Hash of the guardrail script (hex-encoded)
        #[arg(long, value_name = "HASH")]
        constitution_script_hash: Option<String>,
    },
    /// Create a hard fork initiation action
    #[command(name = "create-hardfork")]
    CreateHardFork(HardFork),
    #[command(name = "create-hard-fork-initiation", hide = true)]
    OldHardFork(HardFork),
    /// Create a protocol parameters update action
    CreateProtocolParametersUpdate(Box<ParametersUpdate>),
    /// Create an action that changes the constitutional committee
    #[command(name = "update-committee")]
    UpdateCommittee(UpdateCommittee),
    #[command(name = "create-update-committee", hide = true)]
    OldUpdateCommittee(UpdateCommittee),
    /// Create a treasury withdrawal action
    CreateTreasuryWithdrawal {
        #[command(flatten)]
        proposal: Proposal,
        #[command(flatten)]
        withdrawals: Withdrawals,
        /// Hash of the guardrail script (hex-encoded)
        #[arg(long, value_name = "HASH")]
        constitution_script_hash: Option<String>,
    },
    #[command(hide = true)]
    HashAnchorData {
        #[arg(long)]
        file_binary: Option<PathBuf>,
        #[arg(long)]
        file_text: Option<PathBuf>,
    },
    /// View a governance action
    View {
        #[arg(long, value_name = "FILEPATH")]
        action_file: PathBuf,
        /// JSON, which is the default
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
}

/// What every proposal has.
#[derive(Args, Debug)]
pub(super) struct Proposal {
    /// The stake addresses of the action are those of mainnet
    #[arg(long, conflicts_with = "testnet")]
    mainnet: bool,
    /// The stake addresses of the action are those of a test network
    #[arg(long)]
    testnet: bool,
    /// Deposit of the action, in lovelace
    #[arg(long, value_name = "NATURAL", value_parser = digits, required_unless_present = "deposit")]
    governance_action_deposit: Option<u64>,
    #[arg(long, hide = true, value_parser = digits, conflicts_with = "governance_action_deposit")]
    deposit: Option<u64>,
    #[command(flatten)]
    deposit_return: DepositReturn,
    /// URL of the text about the proposal
    #[arg(long, value_name = "TEXT", value_parser = url)]
    anchor_url: String,
    /// Hash of the text about the proposal
    #[arg(long, value_name = "HASH")]
    anchor_data_hash: String,
    /// Download the text from its URL and check the hash
    #[arg(long)]
    check_anchor_data: bool,
    /// File for the action
    #[arg(long, value_name = "FILEPATH")]
    out_file: PathBuf,
}

/// Who gets the deposit back.
#[derive(Debug)]
struct DepositReturn(Chosen);

const OLD_RETURN: &[Choice] = &[Choice {
    name: "return-addr",
    form: Form::StakeAddress,
    help: "",
}];

fn error(kind: ErrorKind, text: &str) -> clap::Error {
    clap::Error::raw(kind, format!("{text}\n"))
}

impl Args for DepositReturn {
    fn augment_args(command: Command) -> Command {
        let old = Arg::new("return-addr").long("return-addr").hide(true);
        choices::one_of(command, "deposit return", choices::DEPOSIT_RETURN)
            .arg(old)
            .mut_group("deposit return", |group: ArgGroup| group.arg("return-addr"))
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for DepositReturn {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        choices::chosen(matches, choices::DEPOSIT_RETURN)
            .or_else(|| choices::chosen(matches, OLD_RETURN))
            .map(Self)
            .ok_or_else(|| error(ErrorKind::MissingRequiredArgument, "no deposit return"))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// The last enacted action of the same kind.
#[derive(Args, Debug)]
pub(super) struct Previous {
    /// Transaction of the previous governance action
    #[arg(long, value_name = "TXID", requires = "prev_governance_action_index")]
    prev_governance_action_tx_id: Option<String>,
    /// Index of the previous governance action in its transaction
    #[arg(long, value_name = "WORD16", requires = "prev_governance_action_tx_id")]
    prev_governance_action_index: Option<u16>,
}

impl Previous {
    fn to_cbor(&self) -> Result<Vec<u8>> {
        let ids = (
            &self.prev_governance_action_tx_id,
            self.prev_governance_action_index,
        );
        let (Some(id), Some(index)) = ids else {
            return Ok(vec![0xf6]);
        };
        let id = parse_hash32(id, "--prev-governance-action-tx-id")?;
        Ok([&[0x82][..], &cbor_bytes(&id), &encode_uint(index.into())].concat())
    }
}

#[derive(Args, Debug)]
pub(super) struct HardFork {
    #[command(flatten)]
    proposal: Proposal,
    #[command(flatten)]
    previous: Previous,
    /// Major protocol version to fork into: the next one after the current
    #[arg(long, value_name = "MAJOR", value_parser = major_version)]
    protocol_major_version: u64,
    /// Minor protocol version, 0 when the major version goes up
    #[arg(long, value_name = "MINOR")]
    protocol_minor_version: u32,
}

/// Up to `MaxVersion` of cardano-ledger-binary (12.0.1 `Version.hs` L63).
fn major_version(text: &str) -> Result<u64, String> {
    const HIGHEST: u64 = 13;
    match digits(text)? {
        version @ 0..=HIGHEST => Ok(version),
        version => Err(format!(
            "{version} is above the highest major version, {HIGHEST}"
        )),
    }
}

#[derive(Args, Debug)]
pub(super) struct ParametersUpdate {
    #[command(flatten)]
    proposal: Proposal,
    #[command(flatten)]
    previous: Previous,
    /// Hash of the guardrail script (hex-encoded)
    #[arg(long, value_name = "HASH")]
    constitution_script_hash: Option<String>,
    /// JSON file with the changes
    #[arg(long, hide = true)]
    protocol_parameters_update: Option<PathBuf>,
    #[command(flatten)]
    changes: ParameterOptions,
}

#[derive(Args, Debug)]
pub(super) struct UpdateCommittee {
    #[command(flatten)]
    proposal: Proposal,
    #[command(flatten)]
    previous: Previous,
    #[command(flatten)]
    members: Members,
    /// Share of YES votes in the new committee that an action needs, such as 2/3 or 0.67
    #[arg(long, value_name = "RATIONAL", value_parser = margin)]
    threshold: Margin,
}

#[derive(Debug)]
struct Members {
    removed: Vec<Chosen>,
    /// With the epoch in which the term ends
    added: Vec<(Chosen, u64)>,
    /// `HASH,EPOCH` was given.
    has_old_form: bool,
}

const ADDED_HASH: &str = "add-cc-cold-verification-key-hash";

fn number(option: &str, (place, text): (usize, String)) -> Result<(usize, u64), clap::Error> {
    let number = digits(&text)
        .map_err(|e| error(ErrorKind::ValueValidation, &format!("--{option}: {e}")))?;
    Ok((place, number))
}

impl Args for Members {
    fn augment_args(command: Command) -> Command {
        let epoch = Arg::new("epoch")
            .long("epoch")
            .value_name("NATURAL")
            .action(ArgAction::Append)
            .help("Epoch in which the term of the added member beside it ends");
        let command = choices::any_of(command, choices::REMOVED_MEMBERS);
        choices::any_of(command, choices::ADDED_MEMBERS).arg(epoch)
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for Members {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        let removed = choices::all(matches, choices::REMOVED_MEMBERS);
        let mut added = choices::all(matches, choices::ADDED_MEMBERS);
        let mut epochs = take(matches, "epoch")
            .into_iter()
            .map(|epoch| number("epoch", epoch))
            .collect::<Result<Vec<_>, _>>()?;
        let mut has_old_form = false;
        for (place, chosen) in &mut added {
            if chosen.choice.name != ADDED_HASH {
                continue;
            }
            if let Some((hash, epoch)) = chosen.text.split_once(',') {
                epochs.push(number(ADDED_HASH, (*place, epoch.to_owned()))?);
                chosen.text = hash.to_owned();
                has_old_form = true;
            }
        }
        epochs.sort_unstable();
        Ok(Self {
            removed: removed.into_iter().map(|(_, chosen)| chosen).collect(),
            added: choices::pairs(added, epochs, ("--add-cc-cold-* option", "--epoch"))?,
            has_old_form,
        })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// Who gets how much.
#[derive(Debug)]
pub(super) struct Withdrawals(Vec<(Chosen, u64)>);

impl Args for Withdrawals {
    fn augment_args(command: Command) -> Command {
        let transfer = Arg::new("transfer")
            .long("transfer")
            .value_name("LOVELACE")
            .action(ArgAction::Append)
            .required(true)
            .help(
                "Amount from the treasury for the --funds-receiving-stake-* option beside it. Both \
                 can be repeated for more withdrawals",
            );
        choices::any_of(command, choices::FUNDS_RECEIVING).arg(transfer)
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for Withdrawals {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        let receivers = choices::all(matches, choices::FUNDS_RECEIVING);
        let amounts = take(matches, "transfer")
            .into_iter()
            .map(|amount| number("transfer", amount))
            .collect::<Result<Vec<_>, _>>()?;
        let names = ("--funds-receiving-stake-* option", "--transfer");
        choices::pairs(receivers, amounts, names).map(Self)
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

fn stake_address(is_mainnet: bool, credential: &ResolvedCredential) -> Vec<u8> {
    let header = 0xe0 | credential.cred_type << 4 | u8::from(is_mainnet);
    [&[header][..], &credential.hash].concat()
}

/// `[kind, hash]`
fn credential_cbor(credential: &ResolvedCredential) -> Vec<u8> {
    [
        &[0x82, credential.cred_type][..],
        &cbor_bytes(&credential.hash),
    ]
    .concat()
}

/// The guardrail script, or null.
fn script_hash_cbor(hash: &Option<String>) -> Result<Vec<u8>> {
    match hash {
        Some(hash) => {
            let hash = parse_hash28(hash, None, "--constitution-script-hash")?;
            Ok(cbor_bytes(&hash))
        }
        None => Ok(vec![0xf6]),
    }
}

impl Proposal {
    /// Before there were `--mainnet` and `--testnet`, the network was that of `--return-addr`.
    fn is_mainnet(&self) -> Result<bool> {
        let returned = &self.deposit_return.0;
        if self.mainnet || self.testnet {
            Ok(self.mainnet)
        } else if returned.choice.name == OLD_RETURN[0].name {
            Ok(StakeAddress::parse(&returned.text)?.to_bytes()[0] & 1 == 1)
        } else {
            bail!("one of --mainnet and --testnet is required")
        }
    }

    /// Writes the proposal with this action. `renamed` are the old names that the rest of the
    /// command line has.
    fn write(&self, action: &[u8], kind: (&str, &str), mut renamed: Vec<Renamed>) -> Result<()> {
        let (description, written) = kind;
        let is_mainnet = self.is_mainnet()?;
        let deposit = match (self.governance_action_deposit, self.deposit) {
            (Some(deposit), _) => deposit,
            (None, Some(deposit)) => {
                renamed.push(("--deposit", "--governance-action-deposit"));
                deposit
            }
            (None, None) => bail!("--governance-action-deposit is required"),
        };
        if self.deposit_return.0.choice.name == OLD_RETURN[0].name {
            let network = if is_mainnet { "--mainnet" } else { "--testnet" };
            renamed.push(("--return-addr", "--deposit-return-stake-address"));
            if !self.mainnet && !self.testnet {
                renamed.push(("no network", network));
            }
        }
        let returned = stake_address(is_mainnet, &self.deposit_return.0.resolve()?);
        let hash = parse_hash32(&self.anchor_data_hash, "--anchor-data-hash")?;
        if self.check_anchor_data {
            check_url(&self.anchor_url, &hash)?;
        }
        let cbor = [
            &[0x84][..],
            &encode_uint(deposit),
            &cbor_bytes(&returned),
            action,
            &anchor_cbor(&self.anchor_url, &hash),
        ]
        .concat();
        let file = key_file::envelope_text(PROPOSAL, description, &cbor);
        std::fs::write(&self.out_file, file)
            .with_context(|| self.out_file.display().to_string())?;
        old_names(&renamed);
        println!("{written} action written to: {}", self.out_file.display());
        Ok(())
    }
}

impl HardFork {
    fn write(&self, renamed: Vec<Renamed>) -> Result<()> {
        let action = [
            &[0x83, 1][..],
            &self.previous.to_cbor()?,
            &[0x82],
            &encode_uint(self.protocol_major_version),
            &encode_uint(self.protocol_minor_version.into()),
        ]
        .concat();
        let kind = ("Hardfork initiation proposal", "Hard fork initiation");
        self.proposal.write(&action, kind, renamed)
    }
}

impl ParametersUpdate {
    fn write(&self, era: TxEra) -> Result<()> {
        let mut renamed = Vec::new();
        let update = match &self.protocol_parameters_update {
            Some(path) => {
                ensure!(
                    self.changes.is_empty(),
                    "--protocol-parameters-update has all changes in its file, and no other option \
                     for a parameter can be there"
                );
                renamed.push((
                    "--protocol-parameters-update",
                    "an option for each parameter",
                ));
                let name = || path.display().to_string();
                let changes = std::fs::read_to_string(path).with_context(name)?;
                pparams_update::encode(&changes, era).with_context(name)?
            }
            None => self.changes.encode(era)?,
        };
        let action = [
            &[0x84, 0][..],
            &self.previous.to_cbor()?,
            &update,
            &script_hash_cbor(&self.constitution_script_hash)?,
        ]
        .concat();
        let kind = (
            "Update protocol parameters proposal",
            "Protocol parameters update",
        );
        self.proposal.write(&action, kind, renamed)
    }
}

impl UpdateCommittee {
    fn write(&self, mut renamed: Vec<Renamed>) -> Result<()> {
        if self.members.has_old_form {
            renamed.push((
                "--add-cc-cold-verification-key-hash HASH,EPOCH",
                "--add-cc-cold-verification-key-hash HASH --epoch EPOCH",
            ));
        }
        // A `Set` and a `Map` of the ledger: in the order of the credentials, each once.
        let mut removed = BTreeMap::new();
        for chosen in &self.members.removed {
            let member = chosen.resolve()?;
            removed.insert(choices::ledger_key(&member), credential_cbor(&member));
        }
        let mut added = BTreeMap::new();
        for (chosen, epoch) in &self.members.added {
            let member = chosen.resolve()?;
            let entry = [credential_cbor(&member), encode_uint(*epoch)].concat();
            added.insert(choices::ledger_key(&member), entry);
        }
        let removed: Vec<_> = removed.into_values().collect();
        let added: Vec<_> = added.into_values().collect();
        let mut action = vec![0x85, 4];
        action.extend(self.previous.to_cbor()?);
        write_tagged_set(&mut action, &removed);
        write_var_len_map(&mut action, &added);
        action.extend([0xd8, 0x1e, 0x82]);
        action.extend(encode_uint(self.threshold.numerator));
        action.extend(encode_uint(self.threshold.denominator));
        let kind = (
            "New constitutional committee and/or threshold and/or terms proposal",
            "Update committee",
        );
        self.proposal.write(&action, kind, renamed)
    }
}

fn withdrawals_cbor(is_mainnet: bool, withdrawals: &Withdrawals) -> Result<Vec<u8>> {
    let mut entries = BTreeMap::new();
    for (chosen, amount) in &withdrawals.0 {
        let receiver = chosen.resolve()?;
        let address = cbor_bytes(&stake_address(is_mainnet, &receiver));
        let entry = [address, encode_uint(*amount)].concat();
        entries.insert(choices::ledger_key(&receiver), entry);
    }
    let entries: Vec<_> = entries.into_values().collect();
    let mut cbor = Vec::new();
    write_var_len_map(&mut cbor, &entries);
    Ok(cbor)
}

fn hash_file(file: Option<&Path>) -> Result<()> {
    let file = file.context("Must provide either --file-binary or --file-text")?;
    let data = std::fs::read(file).with_context(|| file.display().to_string())?;
    old_names(&[("governance action hash-anchor-data", "hash anchor-data")]);
    println!("{}", dugite_primitives::hash::blake2b_256(&data).to_hex());
    Ok(())
}

impl ActionCommand {
    pub fn run(self, era: TxEra) -> Result<()> {
        match self {
            Self::CreateInfo(proposal) => {
                proposal.write(&[0x81, 6], ("Info proposal", "Info"), Vec::new())
            }
            Self::CreateNoConfidence { proposal, previous } => {
                let action = [&[0x82, 3][..], &previous.to_cbor()?].concat();
                let kind = ("Motion of no confidence proposal", "No-confidence");
                proposal.write(&action, kind, Vec::new())
            }
            Self::CreateConstitution {
                proposal,
                previous,
                constitution_url,
                constitution_hash,
                check_constitution_hash,
                constitution_script_hash,
            } => {
                let hash = parse_hash32(&constitution_hash, "--constitution-hash")?;
                if check_constitution_hash {
                    check_url(&constitution_url, &hash)?;
                }
                let action = [
                    &[0x83, 5][..],
                    &previous.to_cbor()?,
                    &[0x82],
                    &anchor_cbor(&constitution_url, &hash),
                    &script_hash_cbor(&constitution_script_hash)?,
                ]
                .concat();
                let kind = (
                    "Update to the Constitution or policy proposal",
                    "New constitution",
                );
                proposal.write(&action, kind, Vec::new())
            }
            Self::CreateHardFork(action) => action.write(Vec::new()),
            Self::OldHardFork(action) => {
                action.write(vec![("create-hard-fork-initiation", "create-hardfork")])
            }
            Self::CreateProtocolParametersUpdate(action) => action.write(era),
            Self::UpdateCommittee(action) => action.write(Vec::new()),
            Self::OldUpdateCommittee(action) => {
                action.write(vec![("create-update-committee", "update-committee")])
            }
            Self::CreateTreasuryWithdrawal {
                proposal,
                withdrawals,
                constitution_script_hash,
            } => {
                let action = [
                    &[0x83, 2][..],
                    &withdrawals_cbor(proposal.is_mainnet()?, &withdrawals)?,
                    &script_hash_cbor(&constitution_script_hash)?,
                ]
                .concat();
                let kind = ("Treasury withdrawal proposal", "Treasury withdrawal");
                proposal.write(&action, kind, Vec::new())
            }
            Self::HashAnchorData {
                file_binary,
                file_text,
            } => hash_file(file_binary.or(file_text).as_deref()),
            Self::View {
                action_file,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let cbor = vote_files::read_proposal(&action_file)?;
                let action = tx_view::proposal_view(&cbor, era)
                    .with_context(|| action_file.display().to_string())?;
                let shown = friendly::shown(&action, output_yaml);
                friendly::write(&shown, out_file.as_deref())
            }
        }
    }
}
