//! `governance vote`, with the options of cardano-cli 12.0.0.0
//! (`EraBased/Governance/Vote/Option.hs`).

use super::choices::{self, Chosen};
use super::governance::{anchor_cbor, old_names, url};
use super::hash::check_url;
use super::key_file::{self, parse_hash32};
use super::transaction::cbor_bytes;
use super::vote_files::{self, VOTES};
use super::{friendly, tx_view};
use anyhow::{Context, Result};
use clap::error::ErrorKind;
use clap::{ArgGroup, ArgMatches, Args, Command, FromArgMatches, Subcommand};
use dugite_serialization::encode_uint;
use std::path::PathBuf;

#[derive(Subcommand, Debug)]
pub(super) enum VoteCommand {
    /// Create a vote
    Create(Create),
    /// View a vote
    View {
        #[arg(long, value_name = "FILEPATH")]
        vote_file: PathBuf,
        /// JSON, which is the default
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("what").args(["yes", "no", "abstain", "vote"]).required(true)))]
pub(super) struct Create {
    /// Vote for the action
    #[arg(long)]
    yes: bool,
    /// Vote against the action
    #[arg(long)]
    no: bool,
    /// Take part, for neither side
    #[arg(long)]
    abstain: bool,
    #[arg(long, hide = true, ignore_case = true, value_parser = ["yes", "no", "abstain"])]
    vote: Option<String>,
    /// Transaction of the governance action
    #[arg(long, value_name = "TXID")]
    governance_action_tx_id: String,
    /// Index of the governance action in its transaction
    #[arg(long, value_name = "WORD16")]
    governance_action_index: u16,
    #[command(flatten)]
    voter: Voter,
    /// URL of the text about the vote
    #[arg(long, value_name = "TEXT", value_parser = url, requires = "anchor_data_hash")]
    anchor_url: Option<String>,
    /// Hash of the text about the vote
    #[arg(long, value_name = "HASH", requires = "anchor_url")]
    anchor_data_hash: Option<String>,
    /// Download the text from its URL and check the hash
    #[arg(long, requires = "anchor_url")]
    check_anchor_data_hash: bool,
    /// File for the vote
    #[arg(long, value_name = "FILEPATH")]
    out_file: PathBuf,
}

#[derive(Debug)]
struct Voter(Chosen);

impl Args for Voter {
    fn augment_args(command: Command) -> Command {
        choices::one_of(command, "voter", choices::VOTERS)
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for Voter {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        choices::chosen(matches, choices::VOTERS)
            .map(Self)
            .ok_or_else(|| clap::Error::raw(ErrorKind::MissingRequiredArgument, "no voter\n"))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl Create {
    fn write(&self) -> Result<()> {
        let old_vote = self.vote.as_deref().map(str::to_ascii_lowercase);
        // `vote` of the ledger's CDDL
        let (number, vote, option) = match old_vote.as_deref() {
            Some("no") => (0, "No", "--no"),
            Some("yes") => (1, "Yes", "--yes"),
            Some(_) => (2, "Abstain", "--abstain"),
            None if self.no => (0, "No", "--no"),
            None if self.yes => (1, "Yes", "--yes"),
            None => (2, "Abstain", "--abstain"),
        };
        let action = parse_hash32(&self.governance_action_tx_id, "--governance-action-tx-id")?;
        let voter = self.voter.0.resolve()?;
        // `voter` of the CDDL: a key hash has the even number, a script hash the one after it.
        let name = self.voter.0.choice.name;
        let (kind, voter_name) = if name.starts_with("cc-hot") {
            (0, "Constitutional Committee")
        } else if name.starts_with("drep") {
            (2, "DRep")
        } else {
            (4, "Stake Pool Operator")
        };
        let anchor = match (&self.anchor_url, &self.anchor_data_hash) {
            (Some(url), Some(hash)) => {
                let hash = parse_hash32(hash, "--anchor-data-hash")?;
                if self.check_anchor_data_hash {
                    check_url(url, &hash)?;
                }
                anchor_cbor(url, &hash)
            }
            _ => vec![0xf6],
        };
        // `{voter => {action id => [vote, anchor / null]}}`
        let cbor = [
            &[0xa1, 0x82, kind + voter.cred_type][..],
            &cbor_bytes(&voter.hash),
            &[0xa1, 0x82],
            &cbor_bytes(&action),
            &encode_uint(self.governance_action_index.into()),
            &[0x82, number],
            &anchor,
        ]
        .concat();
        std::fs::write(&self.out_file, key_file::envelope_text(VOTES, "", &cbor))
            .with_context(|| self.out_file.display().to_string())?;
        if let Some(old) = &old_vote {
            old_names(&[(&format!("--vote {old}"), option)]);
        }
        println!("Vote file written to: {}", self.out_file.display());
        println!(
            "Vote: {vote} ({voter_name}) on {}#{}",
            self.governance_action_tx_id, self.governance_action_index
        );
        Ok(())
    }
}

impl VoteCommand {
    pub fn run(self) -> Result<()> {
        match self {
            Self::Create(create) => create.write(),
            Self::View {
                vote_file,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let votes = tx_view::votes_view(&vote_files::read_any(&vote_file)?)
                    .with_context(|| vote_file.display().to_string())?;
                let shown = friendly::shown(&votes, output_yaml);
                friendly::write(&shown, out_file.as_deref())
            }
        }
    }
}
