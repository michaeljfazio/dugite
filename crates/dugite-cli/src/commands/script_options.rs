//! What a transaction does with inputs, assets, certificates, withdrawals, votes and proposals, and
//! the options that give the script of each.
//!
//! They belong to the one before them, as in cardano-cli: `--withdrawal A --withdrawal-script-file S
//! --withdrawal B` has a script for A. What has no room there, or has none before it, belongs to the
//! next one: [`by_owner`].

use super::script_data;
use super::transaction::PlutusVersion;
use super::tx_outs::{named_owner, take, Placed};
use clap::builder::ArgAction;
use clap::{Arg, ArgMatches, Args, Command, FromArgMatches};
use std::path::PathBuf;

/// Script data: a datum or a redeemer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Data {
    /// JSON without a schema
    Value(String),
    /// A file in the detailed schema
    File(PathBuf),
    /// A file with CBOR
    CborFile(PathBuf),
}

impl Data {
    pub(super) fn read(&self) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Value(text) => script_data::from_value(text),
            Self::File(path) => script_data::from_json_file(path),
            Self::CborFile(path) => script_data::from_cbor_file(path),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Datum {
    Given(Data),
    /// In the output that is spent
    Inline,
    NotGiven,
}

/// What a Plutus script runs with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Run {
    /// Only an input has one
    pub datum: Datum,
    pub redeemer: Data,
    /// `mem,steps` or `(steps,mem)`
    pub units: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ScriptArgs {
    /// A native script, or a Plutus script with what it runs with
    File(PathBuf, Option<Run>),
    /// A Plutus script in the output `tx_in`. Of a minting script the policy ID too: the file that
    /// would give it is not there.
    PlutusReference {
        tx_in: String,
        version: PlutusVersion,
        run: Run,
        policy: Option<String>,
    },
    /// A native script in the output `tx_in`
    SimpleReference {
        tx_in: String,
        policy: Option<String>,
    },
}

/// An input, a certificate and so on, with its script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Scripted {
    /// The argument
    pub text: String,
    /// More than one only for `--mint`
    pub scripts: Vec<ScriptArgs>,
}

#[derive(Debug, Default)]
pub(super) struct ScriptOptions {
    pub tx_ins: Vec<Scripted>,
    pub mints: Vec<Scripted>,
    pub certificates: Vec<Scripted>,
    pub withdrawals: Vec<Scripted>,
    pub votes: Vec<Scripted>,
    pub proposals: Vec<Scripted>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    File,
    CborFile,
    Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    ScriptFile,
    PlutusReference,
    SimpleReference,
    Version(PlutusVersion),
    Datum(Form),
    InlineDatum,
    Redeemer(Form),
    Units,
    Policy,
}

const SCRIPT: usize = 0;
const VERSION: usize = 1;
const DATUM: usize = 2;
const REDEEMER: usize = 3;
const UNITS: usize = 4;
const POLICY: usize = 5;

/// The options that one script has, by their place above.
type Slots = [Option<(&'static ScriptOption, String)>; 6];

/// Where the script is: options that go together have the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    File,
    PlutusReference,
    SimpleReference,
    /// With either reference
    Reference,
}

#[derive(Debug, PartialEq, Eq)]
struct ScriptOption {
    name: &'static str,
    kind: Kind,
    at: At,
}

const fn option(name: &'static str, kind: Kind, at: At) -> ScriptOption {
    ScriptOption { name, kind, at }
}

impl ScriptOption {
    fn slot(&self) -> usize {
        match self.kind {
            Kind::ScriptFile | Kind::PlutusReference | Kind::SimpleReference => SCRIPT,
            Kind::Version(_) => VERSION,
            Kind::Datum(_) | Kind::InlineDatum => DATUM,
            Kind::Redeemer(_) => REDEEMER,
            Kind::Units => UNITS,
            Kind::Policy => POLICY,
        }
    }

    fn is_flag(&self) -> bool {
        matches!(self.kind, Kind::Version(_) | Kind::InlineDatum)
    }

    fn goes_with(&self, script: &Self) -> bool {
        match self.at {
            At::Reference => script.at != At::File,
            at => script.at == at,
        }
    }

    fn help(&self, group: &Group) -> String {
        let owner = group.owner;
        let index = if group.indexed {
            format!(
                " `INDEX:` before it names the {}, counted from 0.",
                group.noun
            )
        } else {
            String::new()
        };
        let form = |form| match form {
            Form::File => "a file in the detailed JSON schema: `{\"int\": 42}`",
            Form::CborFile => "a file with its CBOR",
            Form::Value => "JSON without a schema: `42`",
        };
        match self.kind {
            Kind::ScriptFile => format!(
                "Script of the --{owner} before it: a native script, or a Plutus script, which \
                 needs its redeemer and execution units too.{index}"
            ),
            Kind::PlutusReference => format!(
                "The Plutus script of the --{owner} before it is the reference script of this \
                 output (tx_hash#index).{index}"
            ),
            Kind::SimpleReference => format!(
                "The native script of the --{owner} before it is the reference script of this \
                 output (tx_hash#index).{index}"
            ),
            Kind::Version(PlutusVersion::V4) => {
                "Dijkstra: the reference script is of PlutusV4".into()
            }
            Kind::Version(version) => format!("The reference script is of Plutus{version:?}"),
            Kind::Datum(kind) => format!(
                "Datum of the --{owner} before it, {}. Only a PlutusV3 or PlutusV4 script can do \
                 without a datum.{index}",
                form(kind)
            ),
            Kind::InlineDatum => {
                format!("The output that the --{owner} before it spends has its datum inline")
            }
            Kind::Redeemer(kind) => format!(
                "Redeemer of the script of the --{owner} before it, {}.{index}",
                form(kind)
            ),
            Kind::Units => format!(
                "Execution units budget of the script of the --{owner} before it, `mem,steps` \
                 (e.g. `1000000,500000000`), or `(steps,mem)` as in cardano-cli.{index}"
            ),
            Kind::Policy => "Policy ID of the minting script in the reference before it".into(),
        }
    }

    fn arg(&'static self, group: &Group) -> Arg {
        let arg = Arg::new(self.name)
            .long(self.name)
            .help(self.help(group))
            .action(ArgAction::Append);
        if self.is_flag() {
            return arg
                .num_args(0)
                .default_missing_value("true")
                .value_name("PRESENT");
        }
        let value = match self.kind {
            Kind::PlutusReference | Kind::SimpleReference => "TX_IN",
            Kind::Datum(Form::Value) | Kind::Redeemer(Form::Value) => "JSON",
            Kind::Units => "MEM,STEPS",
            Kind::Policy => "HASH",
            _ => "FILE",
        };
        let is_json = matches!(
            self.kind,
            Kind::Datum(Form::Value) | Kind::Redeemer(Form::Value)
        );
        arg.value_name(value).allow_hyphen_values(is_json)
    }
}

/// The options of the script of `--<owner>`.
struct Group {
    owner: &'static str,
    noun: &'static str,
    /// `INDEX:VALUE` names the owner
    indexed: bool,
    /// Several scripts for one owner, each with its policy
    mint: bool,
    options: &'static [&'static [ScriptOption]],
}

impl Group {
    fn all(&self) -> impl Iterator<Item = &'static ScriptOption> {
        self.options.iter().flat_map(|options| options.iter())
    }
}

/// The redeemer and the units, with names that start with `$prefix`.
macro_rules! run_options {
    ($prefix:literal, $at:expr) => {
        &[
            option(
                concat!($prefix, "-redeemer-file"),
                Kind::Redeemer(Form::File),
                $at,
            ),
            option(
                concat!($prefix, "-redeemer-cbor-file"),
                Kind::Redeemer(Form::CborFile),
                $at,
            ),
            option(
                concat!($prefix, "-redeemer-value"),
                Kind::Redeemer(Form::Value),
                $at,
            ),
            option(concat!($prefix, "-execution-units"), Kind::Units, $at),
        ]
    };
}

macro_rules! datum_options {
    ($prefix:literal, $at:expr) => {
        &[
            option(
                concat!($prefix, "-datum-file"),
                Kind::Datum(Form::File),
                $at,
            ),
            option(
                concat!($prefix, "-datum-cbor-file"),
                Kind::Datum(Form::CborFile),
                $at,
            ),
            option(
                concat!($prefix, "-datum-value"),
                Kind::Datum(Form::Value),
                $at,
            ),
            option(
                concat!($prefix, "-inline-datum-present"),
                Kind::InlineDatum,
                $at,
            ),
        ]
    };
}

macro_rules! file_option {
    ($prefix:literal) => {
        &[option(
            concat!($prefix, "-script-file"),
            Kind::ScriptFile,
            At::File,
        )]
    };
}

macro_rules! reference_options {
    ($prefix:literal, $($version:ident $suffix:literal),+) => {
        &[
            option(concat!($prefix, "-tx-in-reference"), Kind::PlutusReference, At::PlutusReference),
            $(option(
                concat!($prefix, "-plutus-script-", $suffix),
                Kind::Version(PlutusVersion::$version),
                At::PlutusReference,
            ),)+
        ]
    };
}

const TX_IN: Group = Group {
    owner: "tx-in",
    noun: "input",
    indexed: true,
    mint: false,
    options: &[
        file_option!("tx-in"),
        datum_options!("tx-in", At::File),
        run_options!("tx-in", At::File),
        reference_options!("spending", V2 "v2", V3 "v3", V4 "v4"),
        datum_options!("spending-reference-tx-in", At::PlutusReference),
        run_options!("spending-reference-tx-in", At::PlutusReference),
        &[option(
            "simple-script-tx-in-reference",
            Kind::SimpleReference,
            At::SimpleReference,
        )],
    ],
};
const MINT: Group = Group {
    owner: "mint",
    noun: "value",
    indexed: false,
    mint: true,
    options: &[
        file_option!("mint"),
        run_options!("mint", At::File),
        reference_options!("mint", V2 "v2", V3 "v3", V4 "v4"),
        run_options!("mint-reference-tx-in", At::PlutusReference),
        &[
            option(
                "simple-minting-script-tx-in-reference",
                Kind::SimpleReference,
                At::SimpleReference,
            ),
            option("policy-id", Kind::Policy, At::Reference),
        ],
    ],
};
const CERTIFICATE: Group = Group {
    owner: "certificate-file",
    noun: "certificate",
    indexed: false,
    mint: false,
    options: &[
        file_option!("certificate"),
        run_options!("certificate", At::File),
        reference_options!("certificate", V2 "v2", V3 "v3", V4 "v4"),
        run_options!("certificate-reference-tx-in", At::PlutusReference),
    ],
};
const WITHDRAWAL: Group = Group {
    owner: "withdrawal",
    noun: "withdrawal",
    indexed: false,
    mint: false,
    options: &[
        file_option!("withdrawal"),
        run_options!("withdrawal", At::File),
        reference_options!("withdrawal", V2 "v2", V3 "v3", V4 "v4"),
        run_options!("withdrawal-reference-tx-in", At::PlutusReference),
    ],
};
/// Governance came with PlutusV3: cardano-cli has no option for an older reference script here.
const VOTE: Group = Group {
    owner: "vote-file",
    noun: "vote file",
    indexed: false,
    mint: false,
    options: &[
        file_option!("vote"),
        run_options!("vote", At::File),
        reference_options!("vote", V3 "v3", V4 "v4"),
        run_options!("vote-reference-tx-in", At::PlutusReference),
    ],
};
const PROPOSAL: Group = Group {
    owner: "proposal-file",
    noun: "proposal",
    indexed: false,
    mint: false,
    options: &[
        file_option!("proposal"),
        run_options!("proposal", At::File),
        reference_options!("proposal", V3 "v3", V4 "v4"),
        run_options!("proposal-reference-tx-in", At::PlutusReference),
    ],
};

fn owner_arg(group: &Group) -> Arg {
    let arg = Arg::new(group.owner)
        .long(group.owner)
        .action(ArgAction::Append);
    match group.owner {
        "tx-in" => arg
            .num_args(1..)
            .value_name("TX_IN")
            .help("Transaction inputs (format: tx_hash#index)"),
        "mint" => arg
            .value_name("VALUE")
            .allow_hyphen_values(true)
            .help(
                "Mint or burn tokens: `5 policy_id.asset_name + -3 policy_id.asset_name`, as in \
                 cardano-cli, or `policy_id.asset_name+5` and `policy_id.asset_name-3`. The scripts \
                 of its policies follow it",
            ),
        "certificate-file" => arg
            .alias("certificate")
            .short_alias('c')
            .value_name("FILE")
            .help("Certificate files to include"),
        "withdrawal" => arg
            .value_name("WITHDRAWAL")
            .help("Withdrawal (format: stake_address+amount)"),
        "vote-file" => arg.value_name("FILE").help(
            "Vote file(s) to include in the transaction (Conway governance). Text-envelope file \
             with the type \"Governance voting procedures\"",
        ),
        _ => arg.value_name("FILE").help(
            "Proposal file(s) to include in the transaction (Conway governance). Text-envelope \
             file with type containing \"Proposal\"",
        ),
    }
}

impl Args for ScriptOptions {
    fn augment_args(command: Command) -> Command {
        [&TX_IN, &MINT, &CERTIFICATE, &WITHDRAWAL, &VOTE, &PROPOSAL]
            .into_iter()
            .fold(command, |command, group| {
                command
                    .arg(owner_arg(group))
                    .args(group.all().map(|option| option.arg(group)))
            })
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for ScriptOptions {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        let mut read = |group: &Group| {
            let owners = take(matches, group.owner);
            let options = group
                .all()
                .flat_map(|option| {
                    let texts = take(matches, option.name);
                    texts.into_iter().map(move |placed| (option, placed))
                })
                .collect();
            group_scripts(group, owners, options).map_err(|message| {
                clap::Error::raw(clap::error::ErrorKind::ValueValidation, message + "\n")
            })
        };
        Ok(Self {
            tx_ins: read(&TX_IN)?,
            mints: read(&MINT)?,
            certificates: read(&CERTIFICATE)?,
            withdrawals: read(&WITHDRAWAL)?,
            votes: read(&VOTE)?,
            proposals: read(&PROPOSAL)?,
        })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// The options of one group, by their place on the command line.
type Options = Vec<(&'static ScriptOption, Placed)>;

fn group_scripts(
    group: &Group,
    owners: Vec<Placed>,
    mut options: Options,
) -> Result<Vec<Scripted>, String> {
    let (places, texts): (Vec<usize>, Vec<String>) = owners.into_iter().unzip();
    options.sort_by_key(|(_, (place, _))| *place);
    let scripts = if group.mint {
        by_mint(group, &places, options)?
    } else {
        by_owner(group, &places, &texts, options)?
    };
    let mut scripted = Vec::new();
    for (index, (text, slots)) in texts.into_iter().zip(scripts).enumerate() {
        let scripts = slots
            .into_iter()
            .map(|slots| {
                script_args(group, slots)
                    .map_err(|e| format!("{} {index} ({text}) {e}", group.noun))
            })
            .collect::<Result<_, _>>()?;
        scripted.push(Scripted { text, scripts });
    }
    Ok(scripted)
}

/// The scripts of each `--mint`: every option that a script has already begins the next one.
fn by_mint(group: &Group, places: &[usize], options: Options) -> Result<Vec<Vec<Slots>>, String> {
    let mut scripts: Vec<Vec<Slots>> = vec![Vec::new(); places.len()];
    for (option, (place, text)) in options {
        let before = places.iter().rposition(|owner| *owner < place);
        // The scripts of the only --mint can also stand before it
        let index = before.or((places.len() == 1).then_some(0));
        let index =
            index.ok_or_else(|| format!("--{} has no --{} before it", option.name, group.owner))?;
        let of_mint = &mut scripts[index];
        let is_full = |script: &Slots| script[option.slot()].is_some();
        if of_mint.last().is_none_or(is_full) {
            of_mint.push(Slots::default());
        }
        if let Some(script) = of_mint.last_mut() {
            script[option.slot()] = Some((option, text));
        }
    }
    Ok(scripts)
}

/// The options of each owner, as cardano-cli gives them. Its parser is `many` of an owner with the
/// options of one script, which come in any order. It goes on to the next owner at the first
/// option that has no room (`searchParser` for `BindP`, optparse-applicative 0.19.0.0
/// `Options/Applicative/Common.hs`). So the options before the first owner are those of that one,
/// and of two scripts after an owner the second one is that of the next owner. `INDEX:` is
/// dugite-cli's own and names the owner.
fn by_owner(
    group: &Group,
    places: &[usize],
    texts: &[String],
    options: Options,
) -> Result<Vec<Vec<Slots>>, String> {
    let who = |index: usize| format!("{} {index} ({})", group.noun, texts[index]);
    let mut scripts = vec![Slots::default(); places.len()];
    let mut named = Vec::new();
    // The owners so far, and the options that are for the next one, with the reason if there is none
    let mut owners = 0;
    let mut waiting = Slots::default();
    let mut no_owner = String::new();
    for (option, (place, text)) in options {
        let name = format!("--{}", option.name);
        while places.get(owners).is_some_and(|owner| *owner < place) {
            scripts[owners] = std::mem::take(&mut waiting);
            owners += 1;
        }
        if group.indexed && !option.is_flag() {
            if let Some((index, text)) = named_owner(&name, &text, group.noun, places.len())? {
                named.push((option, index, text));
                continue;
            }
        }
        let is_waiting = waiting.iter().any(Option::is_some);
        let open = match owners.checked_sub(1) {
            Some(last) if !is_waiting && in_the_way(&scripts[last], option).is_none() => {
                &mut scripts[last]
            }
            last => {
                if let Some(other) = in_the_way(&waiting, option) {
                    return Err(format!(
                        "{name} has no --{0}: --{other} before it has none either",
                        group.owner
                    ));
                }
                if !is_waiting {
                    let other = last
                        .and_then(|last| Some((who(last), in_the_way(&scripts[last], option)?)));
                    no_owner = match other {
                        Some((who, other)) => format!(
                            "{name}: {who} has --{other} already, and no --{} follows",
                            group.owner
                        ),
                        None => format!("{name} has no --{}", group.owner),
                    };
                }
                &mut waiting
            }
        };
        open[option.slot()] = Some((option, text));
    }
    if let Some(next) = scripts.get_mut(owners) {
        *next = waiting;
    } else if waiting.iter().any(Option::is_some) {
        return Err(no_owner);
    }
    for (option, index, text) in named {
        let slot = &mut scripts[index][option.slot()];
        if let Some((other, _)) = slot {
            return Err(format!(
                "--{}: {} has --{} already",
                option.name,
                who(index),
                other.name
            ));
        }
        *slot = Some((option, text));
    }
    let script = |slots: Slots| match slots.iter().any(Option::is_some) {
        true => vec![slots],
        false => Vec::new(),
    };
    Ok(scripts.into_iter().map(script).collect())
}

/// The option of a script that leaves no room for `option`: one of the same kind, or one of a
/// script that is somewhere else.
fn in_the_way(slots: &Slots, option: &ScriptOption) -> Option<&'static str> {
    let same = slots[option.slot()].as_ref();
    let elsewhere = || {
        slots
            .iter()
            .flatten()
            .find(|(other, _)| other.at != option.at)
    };
    same.or_else(elsewhere).map(|(other, _)| other.name)
}

/// One script out of its options.
fn script_args(group: &Group, mut slots: Slots) -> Result<ScriptArgs, String> {
    // The first option for something that is missing
    let name = |slot: usize, at: At| {
        group
            .all()
            .find(|option| option.slot() == slot && option.at == at)
            .map_or(String::new(), |option| format!("--{}", option.name))
    };
    let Some((script, text)) = slots[SCRIPT].take() else {
        let at = slots.iter().flatten().map(|(option, _)| option.at).next();
        let at = match at {
            Some(At::Reference) | None => At::SimpleReference,
            Some(at) => at,
        };
        return Err(format!("needs {} too", name(SCRIPT, at)));
    };
    if let Some((stray, _)) = slots.iter().flatten().find(|(o, _)| !o.goes_with(script)) {
        return Err(format!(
            "has --{}, which does not go with --{}",
            stray.name, script.name
        ));
    }
    let needed: &[usize] = match script.kind {
        Kind::PlutusReference => &[VERSION, REDEEMER, UNITS],
        // A Plutus script, not a native one
        Kind::ScriptFile if slots.iter().any(Option::is_some) => &[REDEEMER, UNITS],
        _ => &[],
    };
    let mut missing: Vec<String> = needed
        .iter()
        .filter(|slot| slots[**slot].is_none())
        .map(|slot| name(*slot, script.at))
        .collect();
    if group.mint && script.at != At::File && slots[POLICY].is_none() {
        missing.push(name(POLICY, At::Reference));
    }
    if !missing.is_empty() {
        return Err(format!("needs {} too", missing.join(", ")));
    }

    let data = |form, text: String| match form {
        Form::File => Data::File(text.into()),
        Form::CborFile => Data::CborFile(text.into()),
        Form::Value => Data::Value(text),
    };
    let datum = match slots[DATUM].take() {
        None => Datum::NotGiven,
        Some((option, text)) => match option.kind {
            Kind::Datum(form) => Datum::Given(data(form, text)),
            _ => Datum::Inline,
        },
    };
    let run = match (slots[REDEEMER].take(), slots[UNITS].take()) {
        (Some((redeemer, text)), Some((_, units))) => match redeemer.kind {
            Kind::Redeemer(form) => Some(Run {
                datum,
                redeemer: data(form, text),
                units,
            }),
            _ => None,
        },
        _ => None,
    };
    let version = match slots[VERSION].take() {
        Some((option, _)) => match option.kind {
            Kind::Version(version) => Some(version),
            _ => None,
        },
        None => None,
    };
    let policy = slots[POLICY].take().map(|(_, policy)| policy);
    Ok(match (script.kind, version, run) {
        (Kind::ScriptFile, _, run) => ScriptArgs::File(text.into(), run),
        (Kind::PlutusReference, Some(version), Some(run)) => ScriptArgs::PlutusReference {
            tx_in: text,
            version,
            run,
            policy,
        },
        _ => ScriptArgs::SimpleReference {
            tx_in: text,
            policy,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser, Debug)]
    struct Cli {
        #[command(flatten)]
        options: ScriptOptions,
        #[arg(long = "fee")]
        _fee: Option<u64>,
    }

    const SHORT: [(&str, &str); 6] = [
        ("-i", "--tx-in"),
        ("-s", "--tx-in-script-file"),
        ("-d", "--tx-in-datum-file"),
        ("-r", "--tx-in-redeemer-file"),
        ("-u", "--tx-in-execution-units"),
        ("-p", "--tx-in-inline-datum-present"),
    ];

    /// `w1` stands for `-s s1 -d d1 -r r1 -u 1`, and `@` for `--withdrawal`.
    fn options(line: &str) -> Result<ScriptOptions, String> {
        let mut words = vec!["test".to_string()];
        for word in line.split_whitespace() {
            let short = SHORT.iter().find(|(short, _)| *short == word);
            match (short, word.split_once('w')) {
                (Some((_, option)), _) => words.push(option.to_string()),
                (None, Some((index, n))) if n.len() == 1 => {
                    for (option, kind) in SHORT[1..5].iter().zip(["s", "d", "r", ""]) {
                        words.extend([option.1.to_string(), format!("{index}{kind}{n}")]);
                    }
                }
                _ => words.push(word.replace('@', "--withdrawal")),
            }
        }
        let cli = Cli::try_parse_from(words).map_err(|error| error.to_string())?;
        Ok(cli.options)
    }

    fn data(data: &Data) -> String {
        match data {
            Data::Value(text) => format!("value:{text}"),
            Data::File(path) => path.display().to_string(),
            Data::CborFile(path) => format!("cbor:{}", path.display()),
        }
    }

    fn run(run: &Run) -> String {
        let datum = match &run.datum {
            Datum::Given(datum) => data(datum),
            Datum::Inline => "inline".into(),
            Datum::NotGiven => "none".into(),
        };
        format!(" {datum} {} {}", data(&run.redeemer), run.units)
    }

    fn show(all: &[Scripted]) -> Vec<String> {
        let script = |args: &ScriptArgs| match args {
            ScriptArgs::File(path, of_script) => {
                let of_script = of_script.as_ref().map(run).unwrap_or_default();
                format!(" {}{of_script}", path.display())
            }
            ScriptArgs::PlutusReference {
                tx_in,
                version,
                run: of_script,
                policy,
            } => {
                let policy = policy.as_deref().unwrap_or("-");
                format!(" {tx_in} {version:?}{} {policy}", run(of_script))
            }
            ScriptArgs::SimpleReference { tx_in, policy } => {
                format!(" {tx_in} simple {}", policy.as_deref().unwrap_or("-"))
            }
        };
        all.iter()
            .map(|one| one.text.clone() + &one.scripts.iter().map(script).collect::<String>())
            .collect()
    }

    #[test]
    fn the_definitions_are_right_for_clap() {
        <Cli as clap::CommandFactory>::command().debug_assert();
    }

    #[test]
    fn the_script_options_belong_to_the_input_before_them() {
        for (line, expected) in [
            ("-i a -i b", vec!["a", "b"]),
            ("-i a w1", vec!["a s1 d1 r1 1"]),
            ("-i a -i b w1", vec!["a", "b s1 d1 r1 1"]),
            ("-i a w1 -i b", vec!["a s1 d1 r1 1", "b"]),
            ("-i a w1 -i b w2", vec!["a s1 d1 r1 1", "b s2 d2 r2 2"]),
            ("-i a -i b w1 -i c", vec!["a", "b s1 d1 r1 1", "c"]),
            ("-i a b w1 -i c", vec!["a", "b s1 d1 r1 1", "c"]),
            (
                "-i a -u 5 -r r -d d --fee 1 -s s -i b",
                vec!["a s d r 5", "b"],
            ),
            ("-i a -s s -p -r r -u 1 -i b", vec!["a s inline r 1", "b"]),
            (
                "-i a -s s -r r -u 1 -i b w2 -i c -s s -r r -u 3 -p",
                vec!["a s none r 1", "b s2 d2 r2 2", "c s inline r 3"],
            ),
            ("-i a -s s -i b", vec!["a s", "b"]),
            (
                "-i a -s s --tx-in-datum-value -1 --tx-in-redeemer-cbor-file r -u 1",
                vec!["a s value:-1 cbor:r 1"],
            ),
            ("--fee 5", vec![]),
        ] {
            assert_eq!(show(&options(line).unwrap().tx_ins), expected, "{line}");
        }
    }

    #[test]
    fn what_the_input_before_has_no_room_for_is_of_the_next_one() {
        for (line, expected) in [
            ("w1 -i a", vec!["a s1 d1 r1 1"]),
            ("w1 -i a -i b", vec!["a s1 d1 r1 1", "b"]),
            ("-s s -i a -d d -r r -u 1", vec!["a s d r 1"]),
            ("w1 -i a w2 -i b", vec!["a s1 d1 r1 1", "b s2 d2 r2 2"]),
            ("-i a w1 w2 -i b", vec!["a s1 d1 r1 1", "b s2 d2 r2 2"]),
            (
                "-i a w1 w2 -i b -i c",
                vec!["a s1 d1 r1 1", "b s2 d2 r2 2", "c"],
            ),
            ("-p -s s -i a -r r -u 1", vec!["a s inline r 1"]),
            (
                "-i a w1 --simple-script-tx-in-reference x -i b",
                vec!["a s1 d1 r1 1", "b x simple -"],
            ),
        ] {
            assert_eq!(show(&options(line).unwrap().tx_ins), expected, "{line}");
        }
        let options = options("--withdrawal-script-file s @ a @ b").unwrap();
        assert_eq!(show(&options.withdrawals), ["a s", "b"]);
    }

    #[test]
    fn a_script_in_an_output_has_options_of_its_own() {
        let line = "-i a --spending-tx-in-reference x --spending-plutus-script-v3 \
                    --spending-reference-tx-in-redeemer-value [1] \
                    --spending-reference-tx-in-execution-units (1,2) \
                    -i b --simple-script-tx-in-reference y \
                    @ c --withdrawal-tx-in-reference z --withdrawal-plutus-script-v2 \
                    --withdrawal-reference-tx-in-redeemer-file r \
                    --withdrawal-reference-tx-in-execution-units 3,4 @ d";
        let options = options(line).unwrap();
        assert_eq!(
            show(&options.tx_ins),
            ["a x V3 none value:[1] (1,2) -", "b y simple -"]
        );
        assert_eq!(show(&options.withdrawals), ["c z V2 none r 3,4 -", "d"]);
    }

    #[test]
    fn a_mint_has_the_scripts_of_all_its_policies() {
        let plutus = "--mint-script-file s --mint-redeemer-file r --mint-execution-units 1,2";
        let reference = "--mint-tx-in-reference x --mint-plutus-script-v3 --policy-id p \
                         --mint-reference-tx-in-redeemer-file r \
                         --mint-reference-tx-in-execution-units 1,2";
        for (line, expected) in [
            (format!("--mint v {plutus}"), "v s none r 1,2"),
            (format!("{plutus} --mint v"), "v s none r 1,2"),
            (
                format!("--mint v {plutus} --mint-script-file n {reference}"),
                "v s none r 1,2 n x V3 none r 1,2 p",
            ),
            (
                "--mint v --simple-minting-script-tx-in-reference x --policy-id p \
                 --simple-minting-script-tx-in-reference y --policy-id q"
                    .into(),
                "v x simple p y simple q",
            ),
        ] {
            assert_eq!(show(&options(&line).unwrap().mints), [expected], "{line}");
        }
    }

    #[test]
    fn an_index_names_the_input() {
        for (line, expected) in [
            ("-i a -i b 0:w1", vec!["a s1 d1 r1 1", "b"]),
            ("1:w2 0:w1 -i a -i b", vec!["a s1 d1 r1 1", "b s2 d2 r2 2"]),
        ] {
            assert_eq!(show(&options(line).unwrap().tx_ins), expected, "{line}");
        }
    }

    #[test]
    fn what_is_not_clear_or_not_complete_is_refused() {
        for (line, message) in [
            ("w1", "--tx-in-script-file has no --tx-in"),
            (
                "w1 w2 -i a -i b",
                "--tx-in-script-file has no --tx-in: --tx-in-script-file before it has none either",
            ),
            (
                "-i a w1 w2",
                "--tx-in-script-file: input 0 (a) has --tx-in-script-file already, and no --tx-in \
                 follows",
            ),
            (
                "-i a w1 -d d2",
                "--tx-in-datum-file: input 0 (a) has --tx-in-datum-file already",
            ),
            (
                "-i a -i b -s s1 -s s2",
                "input 1 (b) has --tx-in-script-file already",
            ),
            (
                "-i a w1 0:w2",
                "input 0 (a) has --tx-in-script-file already",
            ),
            // cardano-cli too goes on to the next input only when this one is complete
            (
                "-i a -s s1 -d d1 w2 -i b",
                "input 0 (a) needs --tx-in-redeemer-file, --tx-in-execution-units too",
            ),
            ("-i a 1:w1", "there is no input 1"),
            (
                "-i a -s s -i b -d d -r r -u 1",
                "input 1 (b) needs --tx-in-script-file too",
            ),
            (
                "-i a w1 -p",
                "--tx-in-inline-datum-present: input 0 (a) has --tx-in-datum-file already",
            ),
            ("-i a -p", "(a) needs --tx-in-script-file too"),
            (
                "-i a -s s -p -p -r r -u 1",
                "input 0 (a) has --tx-in-inline-datum-present already",
            ),
            ("-p -i a", "(a) needs --tx-in-script-file too"),
            (
                "-i a -s s -d d",
                "(a) needs --tx-in-redeemer-file, --tx-in-execution-units too",
            ),
            ("-i a -s s -d d -u 1", "(a) needs --tx-in-redeemer-file too"),
            (
                "-i a -s s -d d -r r",
                "(a) needs --tx-in-execution-units too",
            ),
            ("-i a -d d -r r -u 1", "(a) needs --tx-in-script-file too"),
            ("-i a -u 1", "(a) needs --tx-in-script-file too"),
            (
                "-i a w1 --simple-script-tx-in-reference x",
                "--simple-script-tx-in-reference: input 0 (a) has --tx-in-script-file already",
            ),
            (
                "-i a --spending-tx-in-reference x -r r -u 1",
                "--tx-in-redeemer-file: input 0 (a) has --spending-tx-in-reference already",
            ),
            (
                "-i a --spending-tx-in-reference x",
                "needs --spending-plutus-script-v2, --spending-reference-tx-in-redeemer-file, \
                 --spending-reference-tx-in-execution-units too",
            ),
            (
                "--mint v --simple-minting-script-tx-in-reference x",
                "needs --policy-id too",
            ),
            (
                "--mint v --mint-script-file s --policy-id p",
                "--policy-id, which does not go with --mint-script-file",
            ),
            ("--mint-script-file s", "has no --mint before it"),
            (
                "--withdrawal-script-file s",
                "--withdrawal-script-file has no --withdrawal",
            ),
        ] {
            let error = options(line).unwrap_err();
            assert!(error.contains(message), "{line}: {error}");
        }
    }
}
