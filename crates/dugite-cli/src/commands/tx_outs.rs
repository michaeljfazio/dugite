//! `--tx-out` and the options that belong to one output.
//!
//! As in cardano-cli the place on the command line says which output is meant: the datum and the
//! script belong to the `--tx-out` before them. If there is none, or it has one already, they belong
//! to the next one. `INDEX:VALUE` names the output instead, counted from 0.

use super::script_options::Data;
use clap::builder::ArgAction;
use clap::{Arg, ArgMatches, Args, Command, FromArgMatches};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Datum {
    /// In the output (CIP-32)
    Inline(Data),
    /// Only its hash is in the output
    HashOf(Data),
    /// Its hash is in the output, and the transaction has the datum
    Embedded(Data),
    /// The hash in hex
    Hash(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct TxOut {
    /// `address+amount`
    pub text: String,
    pub datum: Option<Datum>,
    pub reference_script_file: Option<PathBuf>,
}

#[derive(Debug)]
pub(super) struct TxOuts(pub Vec<TxOut>);

/// What the argument of an option is.
enum Kind {
    Datum(fn(String) -> Datum),
    ReferenceScript,
}

struct OutOption {
    name: &'static str,
    value: &'static str,
    kind: Kind,
    help: &'static str,
}

const OWNER: &str = "tx-out";

macro_rules! data {
    ($datum:ident, $form:ident) => {
        Kind::Datum(|text| Datum::$datum(Data::$form(text.into())))
    };
}

const OPTIONS: &[OutOption] = &[
    OutOption {
        name: "tx-out-inline-datum-value",
        value: "[INDEX:]JSON",
        kind: data!(Inline, Value),
        help:
            "Inline datum (CIP-32) of the --tx-out before it, as JSON without a schema: `42` is a \
               number and `{\"int\": 42}` a map, as in cardano-cli. `INDEX:JSON` names the output, \
               counted from 0",
    },
    OutOption {
        name: "tx-out-inline-datum-file",
        value: "[INDEX:]FILE",
        kind: data!(Inline, File),
        help:
            "File with the inline datum (CIP-32) of the --tx-out before it, in the detailed JSON \
               schema: `{\"int\": 42}`. `INDEX:FILE` names the output, counted from 0",
    },
    OutOption {
        name: "tx-out-inline-datum-cbor-file",
        value: "[INDEX:]FILE",
        kind: data!(Inline, CborFile),
        help: "File with the CBOR of the inline datum (CIP-32) of the --tx-out before it",
    },
    OutOption {
        name: "tx-out-datum-hash",
        value: "[INDEX:]HASH",
        kind: Kind::Datum(Datum::Hash),
        help:
            "Hash of the datum of the --tx-out before it. Whoever spends the output needs the datum",
    },
    OutOption {
        name: "tx-out-datum-hash-value",
        value: "[INDEX:]JSON",
        kind: data!(HashOf, Value),
        help: "Like --tx-out-datum-hash, with the hash of this datum, JSON without a schema",
    },
    OutOption {
        name: "tx-out-datum-hash-file",
        value: "[INDEX:]FILE",
        kind: data!(HashOf, File),
        help: "Like --tx-out-datum-hash, with the hash of the datum in this file, in the detailed \
               JSON schema",
    },
    OutOption {
        name: "tx-out-datum-hash-cbor-file",
        value: "[INDEX:]FILE",
        kind: data!(HashOf, CborFile),
        help: "Like --tx-out-datum-hash, with the hash of the datum in this file with CBOR",
    },
    OutOption {
        name: "tx-out-datum-embed-value",
        value: "[INDEX:]JSON",
        kind: data!(Embedded, Value),
        help: "Like --tx-out-datum-hash-value, and the transaction has the datum too",
    },
    OutOption {
        name: "tx-out-datum-embed-file",
        value: "[INDEX:]FILE",
        kind: data!(Embedded, File),
        help: "Like --tx-out-datum-hash-file, and the transaction has the datum too",
    },
    OutOption {
        name: "tx-out-datum-embed-cbor-file",
        value: "[INDEX:]FILE",
        kind: data!(Embedded, CborFile),
        help: "Like --tx-out-datum-hash-cbor-file, and the transaction has the datum too",
    },
    OutOption {
        name: "tx-out-reference-script-file",
        value: "[INDEX:]FILE",
        kind: Kind::ReferenceScript,
        help: "Script file that the --tx-out before it carries as reference script (CIP-33). \
               `INDEX:FILE` names the output, counted from 0",
    },
];

impl Args for TxOuts {
    fn augment_args(command: Command) -> Command {
        let owner = Arg::new(OWNER)
            .long(OWNER)
            .action(ArgAction::Append)
            .num_args(1..)
            .value_name("TX_OUT")
            .help("Transaction outputs (format: address+amount)");
        let options = OPTIONS.iter().map(|option| {
            Arg::new(option.name)
                .long(option.name)
                .action(ArgAction::Append)
                .value_name(option.value)
                .allow_hyphen_values(option.value.ends_with("JSON"))
                .help(option.help)
        });
        command.arg(owner).args(options)
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for TxOuts {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        let outs = take(matches, OWNER);
        let options = OPTIONS
            .iter()
            .map(|option| (option, take(matches, option.name)))
            .collect();
        group(outs, options).map(Self).map_err(|message| {
            clap::Error::raw(clap::error::ErrorKind::ValueValidation, message + "\n")
        })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// An argument and its place on the command line.
pub(super) type Placed = (usize, String);

/// The arguments of an option, each with its place on the command line.
pub(super) fn take(matches: &mut ArgMatches, id: &str) -> Vec<Placed> {
    let places: Vec<usize> = matches.indices_of(id).into_iter().flatten().collect();
    let texts = matches.remove_many::<String>(id).into_iter().flatten();
    places.into_iter().zip(texts).collect()
}

impl TxOut {
    fn has(&self, option: &OutOption) -> bool {
        match option.kind {
            Kind::Datum(_) => self.datum.is_some(),
            Kind::ReferenceScript => self.reference_script_file.is_some(),
        }
    }

    fn set(&mut self, option: &OutOption, text: String) {
        match option.kind {
            Kind::Datum(datum) => self.datum = Some(datum(text)),
            Kind::ReferenceScript => self.reference_script_file = Some(text.into()),
        }
    }
}

/// Gives the options to the outputs as cardano-cli does. Its parser is `many` of an output with a
/// datum and a script, in any order, and goes on to the next output at the first option that the
/// output has already (`searchParser` for `BindP`, optparse-applicative 0.19.0.0
/// `Options/Applicative/Common.hs`).
fn group(
    tx_outs: Vec<Placed>,
    options: Vec<(&OutOption, Vec<Placed>)>,
) -> Result<Vec<TxOut>, String> {
    let (places, mut outs): (Vec<usize>, Vec<TxOut>) = tx_outs
        .into_iter()
        .map(|(place, text)| {
            let out = TxOut {
                text,
                ..TxOut::default()
            };
            (place, out)
        })
        .unzip();
    let mut options: Vec<(&OutOption, Placed)> = options
        .into_iter()
        .flat_map(|(option, arguments)| arguments.into_iter().map(move |placed| (option, placed)))
        .collect();
    options.sort_by_key(|(_, (place, _))| *place);
    let has_already = |option: &OutOption, index: usize| {
        let noun = match option.kind {
            Kind::Datum(_) => "datum",
            Kind::ReferenceScript => "script",
        };
        format!("--{}: output {index} has a {noun} already", option.name)
    };
    let mut named = Vec::new();
    // The output that the options go to. It can be the next one on the command line.
    let mut open = 0;
    for (option, (place, text)) in options {
        let name = format!("--{}", option.name);
        if let Some((index, text)) = named_owner(&name, &text, "output", outs.len())? {
            named.push((option, index, text));
            continue;
        }
        let given = places.partition_point(|output| *output < place);
        open = open.max(given.saturating_sub(1));
        let mut no_output = format!("{name} has no --tx-out");
        if open < given && outs[open].has(option) {
            no_output = has_already(option, open) + ", and no --tx-out follows";
            open = given;
        }
        let out = outs.get_mut(open).ok_or(no_output)?;
        if out.has(option) {
            return Err(has_already(option, open));
        }
        out.set(option, text);
    }
    for (option, index, text) in named {
        if outs[index].has(option) {
            return Err(has_already(option, index));
        }
        outs[index].set(option, text);
    }
    Ok(outs)
}

/// The `INDEX` of an argument `INDEX:VALUE`, and the value. None for an argument without one.
pub(super) fn named_owner(
    option: &str,
    text: &str,
    noun: &str,
    owners: usize,
) -> Result<Option<(usize, String)>, String> {
    let Some((index, rest)) = text.split_once(':') else {
        return Ok(None);
    };
    if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    match index.parse() {
        Ok(index) if index < owners => Ok(Some((index, rest.to_owned()))),
        _ => Err(format!(
            "{option}: there is no {noun} {index}; {owners} are given, counted from 0"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser, Debug)]
    struct Cli {
        #[command(flatten)]
        outs: TxOuts,
        #[arg(long = "fee")]
        _fee: Option<u64>,
    }

    /// `d` and `s` of every output, or the error.
    fn parse(line: &str) -> Result<Vec<String>, String> {
        let words = line.split_whitespace().map(|word| match word {
            "-d" => "--tx-out-inline-datum-value",
            "-f" => "--tx-out-inline-datum-file",
            "-s" => "--tx-out-reference-script-file",
            "-o" => "--tx-out",
            word => word,
        });
        let cli = Cli::try_parse_from(["test"].into_iter().chain(words))
            .map_err(|error| error.to_string())?;
        let show = |out: TxOut| {
            let datum = match out.datum {
                None => String::new(),
                Some(Datum::Inline(Data::Value(text))) => format!(" d={text}"),
                Some(Datum::Inline(Data::File(path))) => format!(" f={}", path.display()),
                Some(other) => format!(" {other:?}"),
            };
            let script = out
                .reference_script_file
                .map_or(String::new(), |path| format!(" s={}", path.display()));
            out.text + &datum + &script
        };
        Ok(cli.outs.0.into_iter().map(show).collect())
    }

    #[test]
    fn the_definitions_are_right_for_clap() {
        <Cli as clap::CommandFactory>::command().debug_assert();
    }

    #[test]
    fn an_argument_belongs_to_the_output_before_it() {
        for (line, expected) in [
            ("-o a -o b", vec!["a", "b"]),
            ("-o a -o b -d 1", vec!["a", "b d=1"]),
            ("-o a -d 1 -o b", vec!["a d=1", "b"]),
            (
                "-o a -s x -o b -f y -o c -d -3 -s z",
                vec!["a s=x", "b f=y", "c d=-3 s=z"],
            ),
            ("-o a -d 1 --fee 5 -s x -o b", vec!["a d=1 s=x", "b"]),
            ("-o a b -d 1 -o c", vec!["a", "b d=1", "c"]),
            (r#"-o a -d {"1":2}"#, vec![r#"a d={"1":2}"#]),
            (
                "-o a --tx-out-datum-hash 5a -o b --tx-out-datum-hash-value -1 -o c \
                 --tx-out-datum-embed-cbor-file x",
                vec![
                    "a Hash(\"5a\")",
                    "b HashOf(Value(\"-1\"))",
                    "c Embedded(CborFile(\"x\"))",
                ],
            ),
            ("--fee 5", vec![]),
        ] {
            assert_eq!(parse(line).unwrap(), expected, "{line}");
        }
    }

    #[test]
    fn what_the_output_before_has_already_is_of_the_next_one() {
        for (line, expected) in [
            ("-d 1 -o a", vec!["a d=1"]),
            ("-f x -o a -o b", vec!["a f=x", "b"]),
            ("-s x -d 1 -o a", vec!["a d=1 s=x"]),
            ("-d 1 -o a -s x -o b", vec!["a d=1 s=x", "b"]),
            ("-o a -d 1 -d 2 -o b", vec!["a d=1", "b d=2"]),
            ("-o a -d 1 -d 2 -s x -o b", vec!["a d=1", "b d=2 s=x"]),
            ("-o a -d 1 -d 2 -o b -s x", vec!["a d=1", "b d=2 s=x"]),
            ("-o a -o b -s x -s y -o c", vec!["a", "b s=x", "c s=y"]),
            ("-d 1 -o a -d 2 -o b -o c", vec!["a d=1", "b d=2", "c"]),
            ("-d 1 -s 1:x -o a -o b", vec!["a d=1", "b s=x"]),
        ] {
            assert_eq!(parse(line).unwrap(), expected, "{line}");
        }
    }

    #[test]
    fn an_index_names_the_output() {
        for (line, expected) in [
            ("-o a -o b -d 0:1", vec!["a d=1", "b"]),
            ("-d 1:7 -s 0:x -o a -o b", vec!["a s=x", "b d=7"]),
            ("-o a -f 1:x:y -o b -d 0:2", vec!["a d=2", "b f=x:y"]),
        ] {
            assert_eq!(parse(line).unwrap(), expected, "{line}");
        }
    }

    #[test]
    fn what_has_no_output_is_refused() {
        for (line, message) in [
            ("-d 1", "--tx-out-inline-datum-value has no --tx-out"),
            ("-d 1 -f x -o a", "output 0 has a datum already"),
            (
                "-d 1 -o a -d 2",
                "output 0 has a datum already, and no --tx-out follows",
            ),
            ("-o a -d 1 -d 2 -d 3 -o b", "output 1 has a datum already"),
            ("-o a -d 1 -f x", "output 0 has a datum already"),
            ("-o a -o b -d 1 -f 1:x", "output 1 has a datum already"),
            (
                "-o a -d 1 --tx-out-datum-hash 5a",
                "output 0 has a datum already",
            ),
            ("-o a -s x -s y", "output 0 has a script already"),
            ("-o a -d 1:1", "there is no output 1"),
            ("-o a -d 99999999999999999999:1", "there is no output 999"),
            ("-s 0:x", "there is no output 0"),
        ] {
            let error = parse(line).unwrap_err();
            assert!(error.contains(message), "{line}: {error}");
        }
    }
}
