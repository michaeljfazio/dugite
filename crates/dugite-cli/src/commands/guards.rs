//! The guards of a Dijkstra transaction and of a sub-transaction: keys that must sign, and scripts
//! that must accept, although nothing else in it needs them. And the guards that a sub-transaction
//! asks of the transaction that it becomes part of.
//!
//! cardano-cli 12.0.0.0, `EraBased/Script/Guard/{Option,Read}.hs` for a transaction and
//! `EraBased/Transaction/SubTransaction/{Option,Run}.hs` for a sub-transaction.

use super::key_file;
use super::script_file::{era_version, Script};
use super::script_options::Data;
use super::transaction::{parse_execution_units, parse_tx_input, PlutusVersion};
use super::tx_file::TxEra;
use super::tx_outs::{take, Placed};
use anyhow::{bail, ensure, Context, Result};
use clap::builder::ArgAction;
use clap::{Arg, ArgMatches, Args, Command, FromArgMatches};
use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::transaction::ExUnits;
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Key,
    KeyFile,
    KeyHash,
    ScriptFile,
    /// The hash of a script that a sub-transaction has elsewhere
    ScriptHash,
    /// The output with a script, whose hash and language are options of their own
    PlutusReference,
    SimpleReference,
    ReferenceHash,
    ReferenceIsV4,
    /// JSON in the detailed schema
    DataFile,
    DataCborFile,
    /// JSON without a schema
    DataValue,
    Units,
}

const SOURCE: usize = 0;
const HASH: usize = 1;
const LANGUAGE: usize = 2;
const DATA: usize = 3;
const UNITS: usize = 4;

impl Kind {
    /// The place that the option takes: a guard has one option for each.
    fn slot(self) -> usize {
        match self {
            Self::Key
            | Self::KeyFile
            | Self::KeyHash
            | Self::ScriptFile
            | Self::ScriptHash
            | Self::PlutusReference
            | Self::SimpleReference => SOURCE,
            Self::ReferenceHash => HASH,
            Self::ReferenceIsV4 => LANGUAGE,
            Self::DataFile | Self::DataCborFile | Self::DataValue => DATA,
            Self::Units => UNITS,
        }
    }

    /// Whether an option of this kind belongs to a guard that `source` begins.
    fn goes_with(self, source: Self) -> bool {
        let is_reference = matches!(source, Self::PlutusReference | Self::SimpleReference);
        match self.slot() {
            SOURCE => false,
            HASH => is_reference,
            LANGUAGE => source == Self::PlutusReference,
            _ => matches!(
                source,
                Self::ScriptFile | Self::ScriptHash | Self::PlutusReference
            ),
        }
    }
}

#[derive(Debug)]
struct GuardOption {
    name: &'static str,
    kind: Kind,
    help: &'static str,
}

const fn option(name: &'static str, kind: Kind, help: &'static str) -> GuardOption {
    GuardOption { name, kind, help }
}

const REDEEMER_FILE: GuardOption = option(
    "guard-redeemer-file",
    Kind::DataFile,
    "Dijkstra: redeemer of the PlutusV4 guard before it, a file in the detailed JSON schema: \
     `{\"int\": 42}`",
);
const REDEEMER_CBOR_FILE: GuardOption = option(
    "guard-redeemer-cbor-file",
    Kind::DataCborFile,
    "Dijkstra: redeemer of the PlutusV4 guard before it, a file with its CBOR",
);
const REDEEMER_VALUE: GuardOption = option(
    "guard-redeemer-value",
    Kind::DataValue,
    "Dijkstra: redeemer of the PlutusV4 guard before it, JSON without a schema: `42`",
);
const EXECUTION_UNITS: GuardOption = option(
    "guard-execution-units",
    Kind::Units,
    "Dijkstra: execution units budget of the PlutusV4 guard before it, `mem,steps`, or \
     `(steps,mem)` as in cardano-cli",
);

/// The script guards of a transaction. Its key guards are the required signers.
const OF_TRANSACTION: &[GuardOption] = &[
    option(
        "guard-script-file",
        Kind::ScriptFile,
        "Dijkstra: a script that must accept the transaction: a native script, or a PlutusV4 \
         script, which needs its redeemer and execution units too. May be repeated",
    ),
    option(
        "simple-guard-script-tx-in-reference",
        Kind::SimpleReference,
        "Dijkstra: like --guard-script-file, with a native script that is the reference script of \
         this output (tx_hash#index)",
    ),
    option(
        "guard-tx-in-reference",
        Kind::PlutusReference,
        "Dijkstra: like --guard-script-file, with a PlutusV4 script that is the reference script \
         of this output (tx_hash#index)",
    ),
    option(
        "guard-plutus-script-v4",
        Kind::ReferenceIsV4,
        "Dijkstra: the reference script is of PlutusV4",
    ),
    option(
        "guard-script-hash",
        Kind::ReferenceHash,
        "Dijkstra: hash of the guard in the reference before it",
    ),
    REDEEMER_FILE,
    REDEEMER_CBOR_FILE,
    REDEEMER_VALUE,
    EXECUTION_UNITS,
];

/// The guards of a sub-transaction, in the order in which they are given.
const OF_SUB_TRANSACTION: &[GuardOption] = &[
    option(
        "guard-verification-key",
        Kind::Key,
        "A key that must sign the sub-transaction, in bech32 or hex. May be repeated",
    ),
    option(
        "guard-verification-key-file",
        Kind::KeyFile,
        "File with the verification key of a key that must sign the sub-transaction",
    ),
    option(
        "guard-key-hash",
        Kind::KeyHash,
        "Hash of a key that must sign the sub-transaction",
    ),
    option(
        "guard-script-hash",
        Kind::ScriptHash,
        "Hash of a script that must accept the sub-transaction. The script itself has to be in \
         another witness or in a reference input. A PlutusV4 script needs its redeemer and \
         execution units too",
    ),
    option(
        "guard-script-file",
        Kind::ScriptFile,
        "File with a script that must accept the sub-transaction: a native script, or a PlutusV4 \
         script, which needs its redeemer and execution units too",
    ),
    REDEEMER_FILE,
    REDEEMER_CBOR_FILE,
    REDEEMER_VALUE,
    EXECUTION_UNITS,
];

/// What a sub-transaction asks of the transaction around it.
const TOP_LEVEL: &[GuardOption] = &[
    option(
        "top-level-guard-verification-key",
        Kind::Key,
        "A key that must be a guard of the transaction around this one, in bech32 or hex. May be \
         repeated",
    ),
    option(
        "top-level-guard-verification-key-file",
        Kind::KeyFile,
        "File with the verification key of such a key",
    ),
    option(
        "top-level-guard-key-hash",
        Kind::KeyHash,
        "Hash of such a key",
    ),
    option(
        "top-level-guard-script-hash",
        Kind::ScriptHash,
        "Hash of a script that must be a guard of the transaction around this one",
    ),
    option(
        "top-level-guard-script-file",
        Kind::ScriptFile,
        "File with such a script. A PlutusV4 script needs a datum, a native script has none",
    ),
    option(
        "top-level-guard-datum-file",
        Kind::DataFile,
        "Datum for the script guard before it, a file in the detailed JSON schema: `{\"int\": 42}`",
    ),
    option(
        "top-level-guard-datum-cbor-file",
        Kind::DataCborFile,
        "Datum for the script guard before it, a file with its CBOR",
    ),
    option(
        "top-level-guard-datum-value",
        Kind::DataValue,
        "Datum for the script guard before it, JSON without a schema: `42`",
    ),
];

/// One guard as the options give it, by their place above.
type Given = [Option<(&'static GuardOption, String)>; 5];

/// The options go to the guard before them, or to the next one if they are of another guard: a
/// guard has room for one option of a kind, and a key for none.
fn group(options: Vec<(&'static GuardOption, Placed)>) -> Result<Vec<Given>, String> {
    let mut options = options;
    options.sort_by_key(|(_, (place, _))| *place);
    let mut guards: Vec<Given> = Vec::new();
    for (option, (_, text)) in options {
        let slot = option.kind.slot();
        let has_room = |guard: &Given| {
            guard[slot].is_none()
                && match &guard[SOURCE] {
                    Some((source, _)) => option.kind.goes_with(source.kind),
                    None if slot == SOURCE => {
                        let mut others = guard.iter().flatten();
                        others.all(|(other, _)| other.kind.goes_with(option.kind))
                    }
                    None => true,
                }
        };
        if !guards.last().is_some_and(has_room) {
            guards.push(Given::default());
        }
        if let Some(guard) = guards.last_mut() {
            guard[slot] = Some((option, text));
        }
    }
    let without = guards.iter().find(|guard| guard[SOURCE].is_none());
    if let Some((option, text)) = without.and_then(|guard| guard.iter().flatten().next()) {
        return Err(format!(
            "--{} {text} belongs to no script guard",
            option.name
        ));
    }
    Ok(guards)
}

fn augment(command: Command, options: &'static [GuardOption]) -> Command {
    command.args(options.iter().map(|option| {
        let arg = Arg::new(option.name)
            .long(option.name)
            .help(option.help)
            .action(ArgAction::Append);
        let value = match option.kind {
            Kind::ReferenceIsV4 => {
                return arg
                    .num_args(0)
                    .default_missing_value("true")
                    .value_name("PRESENT")
            }
            Kind::Key => "KEY",
            Kind::KeyHash | Kind::ScriptHash | Kind::ReferenceHash => "HASH",
            Kind::KeyFile | Kind::ScriptFile | Kind::DataFile | Kind::DataCborFile => "FILE",
            Kind::PlutusReference | Kind::SimpleReference => "TX_IN",
            Kind::DataValue => "JSON",
            Kind::Units => "MEM,STEPS",
        };
        arg.value_name(value)
            .allow_hyphen_values(option.kind == Kind::DataValue)
    }))
}

fn given(
    matches: &mut ArgMatches,
    options: &'static [GuardOption],
) -> Result<Vec<Given>, clap::Error> {
    let options = options
        .iter()
        .flat_map(|option| {
            let texts = take(matches, option.name);
            texts.into_iter().map(move |placed| (option, placed))
        })
        .collect();
    group(options).map_err(|message| {
        clap::Error::raw(clap::error::ErrorKind::ValueValidation, message + "\n")
    })
}

macro_rules! guard_args {
    ($(#[$doc:meta])* $name:ident, $options:ident) => {
        $(#[$doc])*
        #[derive(Debug, Default)]
        pub(super) struct $name(Vec<Given>);

        impl Args for $name {
            fn augment_args(command: Command) -> Command {
                augment(command, $options)
            }

            fn augment_args_for_update(command: Command) -> Command {
                augment(command, $options)
            }
        }

        impl FromArgMatches for $name {
            fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
                Self::from_arg_matches_mut(&mut matches.clone())
            }

            fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
                given(matches, $options).map(Self)
            }

            fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
                *self = Self::from_arg_matches(matches)?;
                Ok(())
            }
        }
    };
}

guard_args!(
    /// The script guards of a transaction
    ScriptGuards,
    OF_TRANSACTION
);
guard_args!(
    /// The guards of a sub-transaction
    SubGuards,
    OF_SUB_TRANSACTION
);
guard_args!(
    /// What a sub-transaction asks of the transaction around it
    TopLevelGuards,
    TOP_LEVEL
);

/// A guard with what the witness set gets for it.
#[derive(Debug)]
pub(super) struct Guard {
    pub credential: Credential,
    pub script: Option<Script>,
    pub reference: Option<(Hash32, u32)>,
    /// The redeemer's CBOR and the budget of a Plutus script
    pub run: Option<(Vec<u8>, ExUnits)>,
}

impl Guard {
    pub fn key(hash: Hash28) -> Self {
        Self {
            credential: Credential::VerificationKey(hash),
            script: None,
            reference: None,
            run: None,
        }
    }

    /// A Plutus script needs a redeemer, and a native one has none.
    pub fn check_run(&self, is_plutus: bool) -> Result<()> {
        let name = text(&self.credential);
        ensure!(
            !is_plutus || self.run.is_some(),
            "Plutus guard {name} requires --guard-redeemer-* and --guard-execution-units"
        );
        ensure!(
            is_plutus || self.run.is_none(),
            "Native script guard {name} does not accept a redeemer or execution units."
        );
        Ok(())
    }
}

/// `credToText` of cardano-ledger.
fn text(credential: &Credential) -> String {
    let kind = match credential {
        Credential::VerificationKey(_) => "keyHash",
        Credential::Script(_) => "scriptHash",
    };
    format!("{kind}-{}", credential.to_hash())
}

/// The credential as it is in the body.
pub(super) fn credential_cbor(credential: &Credential) -> Vec<u8> {
    let kind = u8::from(matches!(credential, Credential::Script(_)));
    let hash = super::transaction::cbor_bytes(credential.to_hash().as_bytes());
    [&[0x82, kind][..], &hash].concat()
}

/// The order of `Credential`: scripts before keys.
fn ledger_order(credential: &Credential) -> (bool, Hash28) {
    let is_key = matches!(credential, Credential::VerificationKey(_));
    (is_key, *credential.to_hash())
}

fn check_each_once<'a>(
    what: &str,
    credentials: impl Iterator<Item = &'a Credential>,
) -> Result<()> {
    let (mut seen, mut twice) = (BTreeSet::new(), Vec::new());
    for credential in credentials {
        let name = text(credential);
        if !seen.insert(name.clone()) && !twice.contains(&name) {
            twice.push(name);
        }
    }
    ensure!(twice.is_empty(), "Duplicate {what}: {}", twice.join(" "));
    Ok(())
}

fn script_hash(option: &GuardOption, hash: &str) -> Result<Credential> {
    let hash = key_file::parse_hash28(hash, None, &format!("--{}", option.name))?;
    Ok(Credential::Script(Hash28::try_from(hash.as_slice())?))
}

fn data(option: &GuardOption, text: &str) -> Result<Vec<u8>> {
    let data = match option.kind {
        Kind::DataFile => Data::File(text.into()),
        Kind::DataCborFile => Data::CborFile(text.into()),
        _ => Data::Value(text.to_owned()),
    };
    data.read().with_context(|| format!("--{}", option.name))
}

/// The key or the hash of `source`, if it is not a script file or a reference.
fn credential(source: &GuardOption, text: &str) -> Result<Option<Credential>> {
    let option = || format!("--{}", source.name);
    let key = match source.kind {
        Kind::Key => key_file::GUARD.parse_hash(text).with_context(option)?,
        Kind::KeyFile => key_file::GUARD.read_hash(Path::new(text))?,
        Kind::KeyHash => {
            Hash28::try_from(key_file::parse_hash28(text, None, &option())?.as_slice())?
        }
        Kind::ScriptHash => return script_hash(source, text).map(Some),
        _ => return Ok(None),
    };
    Ok(Some(Credential::VerificationKey(key)))
}

/// The guard, but for whether a Plutus script has a redeemer. `other_language` makes the error for a
/// script that is not of PlutusV4.
fn read(
    given: &Given,
    other_language: impl Fn(&str, PlutusVersion) -> anyhow::Error,
) -> Result<Guard> {
    let Some((source, text)) = &given[SOURCE] else {
        bail!("a guard is neither a key nor a script");
    };
    let run = match (&given[DATA], &given[UNITS]) {
        (None, None) => None,
        (Some((option, redeemer)), Some((_, units))) => {
            Some((data(option, redeemer)?, parse_execution_units(units)?))
        }
        (Some(_), None) => bail!("the guard {text} needs --guard-execution-units too"),
        (None, Some(_)) => bail!("the guard {text} needs a --guard-redeemer-* too"),
    };
    if let Some(credential) = credential(source, text)? {
        return Ok(Guard {
            credential,
            script: None,
            reference: None,
            run,
        });
    }
    if source.kind == Kind::ScriptFile {
        let script = Script::read_checked(Path::new(text), era_version(TxEra::Dijkstra))?;
        if let Script::Plutus(version, _) = &script {
            if *version != PlutusVersion::V4 {
                return Err(other_language(text, *version));
            }
        }
        let is_plutus = matches!(script, Script::Plutus(..));
        let guard = Guard {
            credential: Credential::Script(script.hash()),
            script: Some(script),
            reference: None,
            run,
        };
        guard.check_run(is_plutus)?;
        return Ok(guard);
    }
    let Some((option, hash)) = &given[HASH] else {
        bail!("--{} {text} needs --guard-script-hash too", source.name);
    };
    let is_plutus = source.kind == Kind::PlutusReference;
    ensure!(
        !is_plutus || given[LANGUAGE].is_some(),
        "--{} {text} needs --guard-plutus-script-v4 too",
        source.name
    );
    let guard = Guard {
        credential: script_hash(option, hash)?,
        script: None,
        reference: Some(parse_tx_input(text)?),
        run,
    };
    guard.check_run(is_plutus)?;
    Ok(guard)
}

fn wrong_top_level(path: &str, version: PlutusVersion) -> anyhow::Error {
    anyhow::anyhow!("Top-level guard script {path} must be Plutus V4; found Plutus{version:?}.")
}

/// A sub-transaction runs only PlutusV4 scripts.
pub(super) fn wrong_in_sub(version: PlutusVersion) -> anyhow::Error {
    anyhow::anyhow!(
        "Sub-transactions require Plutus V4 for script execution; found Plutus{version:?}."
    )
}

impl ScriptGuards {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The guards of the transaction in the order of the body: the scripts as they are given, then
    /// each key once, ascending (`readDijkstraGuards`).
    pub fn with_keys(&self, keys: impl Iterator<Item = Hash28>) -> Result<Vec<Guard>> {
        let guards = self.0.iter().map(|given| read(given, wrong_top_level));
        let mut guards: Vec<Guard> = guards.collect::<Result<_>>()?;
        check_each_once("guards", guards.iter().map(|guard| &guard.credential))?;
        guards.extend(keys.collect::<BTreeSet<_>>().into_iter().map(Guard::key));
        Ok(guards)
    }
}

impl SubGuards {
    /// In the order in which they are given.
    pub fn read(&self) -> Result<Vec<Guard>> {
        let guards = self
            .0
            .iter()
            .map(|given| read(given, |_, version| wrong_in_sub(version)));
        let guards: Vec<Guard> = guards.collect::<Result<_>>()?;
        check_each_once("guards", guards.iter().map(|guard| &guard.credential))?;
        Ok(guards)
    }
}

impl TopLevelGuards {
    /// Each credential with its datum, or `null`, in CBOR and in the order of the ledger's map.
    pub fn read(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut guards = Vec::new();
        for given in &self.0 {
            let Some((source, text)) = &given[SOURCE] else {
                bail!("a top-level guard is neither a key nor a script");
            };
            let datum = given[DATA]
                .as_ref()
                .map(|(option, text)| data(option, text))
                .transpose()?;
            let credential = match credential(source, text)? {
                Some(credential) => credential,
                None => {
                    let version = era_version(TxEra::Dijkstra);
                    let script = Script::read_checked(Path::new(text), version)?;
                    match &script {
                        Script::Plutus(PlutusVersion::V4, _) => ensure!(
                            datum.is_some(),
                            "Plutus top-level guard {text} requires a datum."
                        ),
                        Script::Plutus(version, _) => return Err(wrong_top_level(text, *version)),
                        Script::Native(_) => ensure!(
                            datum.is_none(),
                            "Native script top-level guard {text} must not have a datum."
                        ),
                    }
                    Credential::Script(script.hash())
                }
            };
            guards.push((credential, datum));
        }
        check_each_once("top-level guards", guards.iter().map(|(guard, _)| guard))?;
        guards.sort_by_key(|(credential, _)| ledger_order(credential));
        let null = || vec![0xf6];
        Ok(guards
            .into_iter()
            .map(|(credential, datum)| (credential_cbor(&credential), datum.unwrap_or_else(null)))
            .collect())
    }
}
