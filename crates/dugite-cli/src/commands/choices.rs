//! Options of which one names a credential: a key, its file or its hash, a script, an address.
//!
//! cardano-cli has such a group for each of the credentials of a governance action and of a vote. In
//! two groups the options can be repeated, each time with an option for the number that belongs to it.

use super::credential::{stake_address_to_credential, ResolvedCredential};
use super::key_file::{self, parse_hash28, KeyKind};
use super::script_file::Script;
use super::tx_outs::take;
use anyhow::Result;
use clap::builder::ArgAction;
use clap::{Arg, ArgGroup, ArgMatches, Command};
use std::path::Path;

/// What the argument of an option is.
#[derive(Debug, Clone, Copy)]
pub(super) enum Form {
    Key(&'static KeyKind),
    KeyFile(&'static KeyKind),
    /// `-` is standard input. cardano-cli has it for the key of a pool and no other.
    KeyFileOrStdin(&'static KeyKind),
    /// In hex, or in bech32 with this prefix
    KeyHash(Option<&'static str>),
    ScriptHash,
    ScriptFile,
    StakeAddress,
}

/// One option of a group.
#[derive(Debug)]
pub(super) struct Choice {
    pub name: &'static str,
    pub form: Form,
    pub help: &'static str,
}

/// An option that was given, with its argument.
#[derive(Debug)]
pub(super) struct Chosen {
    pub choice: &'static Choice,
    pub text: String,
}

impl Chosen {
    pub fn resolve(&self) -> Result<ResolvedCredential> {
        let text = self.text.as_str();
        let option = format!("--{}", self.choice.name);
        let key = |hash: Vec<u8>| ResolvedCredential { cred_type: 0, hash };
        let script = |hash: Vec<u8>| ResolvedCredential { cred_type: 1, hash };
        Ok(match self.choice.form {
            Form::Key(kind) => key(kind.parse_hash(text)?.to_vec()),
            Form::KeyFile(kind) => key(kind.read_hash(Path::new(text))?.to_vec()),
            Form::KeyFileOrStdin(kind) => {
                let path = if text == "-" { "/dev/stdin" } else { text };
                key(kind.read_hash(Path::new(path))?.to_vec())
            }
            Form::KeyHash(prefix) => key(parse_hash28(text, prefix, &option)?),
            Form::ScriptHash => script(parse_hash28(text, None, &option)?),
            Form::ScriptFile => script(Script::read(Path::new(text))?.hash().to_vec()),
            Form::StakeAddress => stake_address_to_credential(text)?,
        })
    }
}

fn arg(choice: &Choice) -> Arg {
    let value = match choice.form {
        Form::Key(_) => "STRING",
        Form::KeyFile(_) | Form::KeyFileOrStdin(_) | Form::ScriptFile => "FILEPATH",
        Form::KeyHash(_) | Form::ScriptHash => "HASH",
        Form::StakeAddress => "ADDRESS",
    };
    Arg::new(choice.name)
        .long(choice.name)
        .value_name(value)
        .help(choice.help)
}

/// Adds the options, of which exactly one is given.
pub(super) fn one_of(command: Command, group: &'static str, choices: &'static [Choice]) -> Command {
    let names = choices.iter().map(|choice| choice.name);
    command
        .args(choices.iter().map(arg))
        .group(ArgGroup::new(group).args(names).required(true))
}

/// The one of `one_of` that was given.
pub(super) fn chosen(matches: &mut ArgMatches, choices: &'static [Choice]) -> Option<Chosen> {
    choices.iter().find_map(|choice| {
        let text = matches.remove_one::<String>(choice.name)?;
        Some(Chosen { choice, text })
    })
}

/// Adds the options, which can be repeated.
pub(super) fn any_of(command: Command, choices: &'static [Choice]) -> Command {
    let args = choices.iter().map(arg);
    command.args(args.map(|arg| arg.action(ArgAction::Append)))
}

/// All of `any_of`, each with its place on the command line, in that order.
pub(super) fn all(matches: &mut ArgMatches, choices: &'static [Choice]) -> Vec<(usize, Chosen)> {
    let mut given: Vec<(usize, Chosen)> = choices
        .iter()
        .flat_map(|choice| {
            let texts = take(matches, choice.name).into_iter();
            texts.map(move |(place, text)| (place, Chosen { choice, text }))
        })
        .collect();
    given.sort_by_key(|(place, _)| *place);
    given
}

/// Puts the credentials and the numbers together. As in cardano-cli (`many ((,) <$> .. <*> ..)`,
/// optparse-applicative) the two can come in either order, but one pair ends before the next begins.
/// `names` says in an error what is meant.
pub(super) fn pairs(
    chosen: Vec<(usize, Chosen)>,
    numbers: Vec<(usize, u64)>,
    names: (&str, &str),
) -> Result<Vec<(Chosen, u64)>, clap::Error> {
    let broken = || {
        let text = format!(
            "each {} needs its own {} beside it, before the next pair begins\n",
            names.0, names.1
        );
        clap::Error::raw(clap::error::ErrorKind::ValueValidation, text)
    };
    if chosen.len() != numbers.len() {
        return Err(broken());
    }
    let mut end = None;
    let mut pairs = Vec::new();
    for ((place, chosen), (other, number)) in chosen.into_iter().zip(numbers) {
        if end.is_some_and(|end| place.min(other) < end) {
            return Err(broken());
        }
        end = Some(place.max(other));
        pairs.push((chosen, number));
    }
    Ok(pairs)
}

/// In the order of the ledger's `Credential`, scripts before keys, as `[kind, hash]`.
pub(super) fn ledger_key(credential: &ResolvedCredential) -> (bool, Vec<u8>) {
    (credential.cred_type == 0, credential.hash.clone())
}

/// The credential of a stake key or script, with `$prefix` before the names of the options.
macro_rules! stake_choices {
    ($prefix:literal) => {
        &[
            Choice {
                name: concat!($prefix, "-verification-key"),
                form: Form::Key(&key_file::STAKE),
                help: "Stake verification key (Bech32 or hex-encoded)",
            },
            Choice {
                name: concat!($prefix, "-verification-key-file"),
                form: Form::KeyFile(&key_file::STAKE),
                help: "File of the stake verification key",
            },
            Choice {
                name: concat!($prefix, "-key-hash"),
                form: Form::KeyHash(None),
                help: "Hash of the stake verification key (hex-encoded)",
            },
            Choice {
                name: concat!($prefix, "-script-file"),
                form: Form::ScriptFile,
                help: "File of the stake script",
            },
            Choice {
                name: concat!($prefix, "-address"),
                form: Form::StakeAddress,
                help: "Stake address (Bech32). Its credential is used, on the network of \
                       --mainnet or --testnet",
            },
        ]
    };
}

pub(super) const DEPOSIT_RETURN: &[Choice] = stake_choices!("deposit-return-stake");
pub(super) const FUNDS_RECEIVING: &[Choice] = stake_choices!("funds-receiving-stake");

/// A cold credential of the constitutional committee.
macro_rules! member_choices {
    ($prefix:literal) => {
        &[
            Choice {
                name: concat!($prefix, "-verification-key"),
                form: Form::Key(&key_file::CC_COLD),
                help: "Cold key of a committee member (hex-encoded)",
            },
            Choice {
                name: concat!($prefix, "-verification-key-file"),
                form: Form::KeyFile(&key_file::CC_COLD),
                help: "File of the cold key of a committee member",
            },
            Choice {
                name: concat!($prefix, "-verification-key-hash"),
                form: Form::KeyHash(None),
                help: "Hash of the cold key of a committee member (hex-encoded)",
            },
            Choice {
                name: concat!($prefix, "-script-hash"),
                form: Form::ScriptHash,
                help: "Hash of the cold script of a committee member (hex-encoded)",
            },
        ]
    };
}

pub(super) const REMOVED_MEMBERS: &[Choice] = member_choices!("remove-cc-cold");
pub(super) const ADDED_MEMBERS: &[Choice] = member_choices!("add-cc-cold");

pub(super) const VOTERS: &[Choice] = &[
    Choice {
        name: "drep-verification-key",
        form: Form::Key(&key_file::DREP),
        help: "DRep verification key (Bech32 or hex-encoded)",
    },
    Choice {
        name: "drep-verification-key-file",
        form: Form::KeyFile(&key_file::DREP),
        help: "File of the DRep verification key",
    },
    Choice {
        name: "drep-key-hash",
        form: Form::KeyHash(Some("drep")),
        help: "Hash of the DRep verification key (Bech32 or hex-encoded)",
    },
    Choice {
        name: "drep-script-hash",
        form: Form::ScriptHash,
        help: "Hash of the DRep script (hex-encoded)",
    },
    Choice {
        name: "stake-pool-verification-key",
        form: Form::Key(&key_file::POOL),
        help: "Stake pool verification key (Bech32 or hex-encoded)",
    },
    Choice {
        name: "stake-pool-verification-extended-key",
        form: Form::Key(&key_file::POOL_EXTENDED),
        help: "Extended stake pool verification key (Bech32 or hex-encoded)",
    },
    Choice {
        name: "cold-verification-key-file",
        form: Form::KeyFileOrStdin(&key_file::POOL),
        help: "File of the stake pool verification key, `-` for standard input",
    },
    Choice {
        name: "stake-pool-id",
        form: Form::KeyHash(Some("pool")),
        help: "Stake pool id (Bech32 or hex-encoded)",
    },
    Choice {
        name: "cc-hot-verification-key",
        form: Form::Key(&key_file::CC_HOT),
        help: "Hot key of a committee member (hex-encoded)",
    },
    Choice {
        name: "cc-hot-verification-key-file",
        form: Form::KeyFile(&key_file::CC_HOT),
        help: "File of the hot key of a committee member",
    },
    Choice {
        name: "cc-hot-key-hash",
        form: Form::KeyHash(None),
        help: "Hash of the hot key of a committee member (hex-encoded)",
    },
    Choice {
        name: "cc-hot-script-hash",
        form: Form::ScriptHash,
        help: "Hash of the hot script of a committee member (hex-encoded)",
    },
];
