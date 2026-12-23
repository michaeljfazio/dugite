//! `--tx-out` and the options that belong to one output.
//!
//! As in cardano-cli the place on the command line says which output is meant: the datum and the
//! script belong to the `--tx-out` before them. A script output that lost its datum to another one
//! can never be spent, so what is not clear is refused. `INDEX:VALUE` names the output instead,
//! counted from 0.

use clap::{ArgMatches, Args, Command, FromArgMatches};
use std::path::PathBuf;

#[derive(Args, Debug)]
struct RawTxOuts {
    /// Transaction outputs (format: address+amount)
    #[arg(long, num_args = 1..)]
    tx_out: Vec<String>,
    /// Inline datum (CIP-32) of the --tx-out before it, as JSON without a schema.
    ///
    /// `42` is a number and `{"int": 42}` a map, as in cardano-cli.
    /// `INDEX:JSON` names the output, counted from 0.
    #[arg(long, value_name = "[INDEX:]JSON", allow_hyphen_values = true)]
    tx_out_inline_datum_value: Vec<String>,
    /// File with the inline datum (CIP-32) of the --tx-out before it, in the detailed JSON schema:
    /// `{"int": 42}`.
    ///
    /// `INDEX:FILE` names the output, counted from 0.
    #[arg(long, value_name = "[INDEX:]FILE")]
    tx_out_inline_datum_file: Vec<String>,
    /// Plutus script text envelope that the --tx-out before it carries as reference script
    /// (CIP-33).
    ///
    /// `INDEX:FILE` names the output, counted from 0.
    #[arg(long, value_name = "[INDEX:]FILE")]
    tx_out_reference_script_file: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Datum {
    /// JSON without a schema
    Value(String),
    /// a file in the detailed schema
    File(PathBuf),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TxOut {
    /// `address+amount`
    pub text: String,
    pub inline_datum: Option<Datum>,
    pub reference_script_file: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) struct TxOuts(pub Vec<TxOut>);

impl Args for TxOuts {
    fn augment_args(command: Command) -> Command {
        RawTxOuts::augment_args(command)
    }

    fn augment_args_for_update(command: Command) -> Command {
        RawTxOuts::augment_args_for_update(command)
    }
}

impl FromArgMatches for TxOuts {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        let positions =
            |id: &str| -> Vec<usize> { matches.indices_of(id).into_iter().flatten().collect() };
        let at = [
            positions("tx_out"),
            positions("tx_out_inline_datum_value"),
            positions("tx_out_inline_datum_file"),
            positions("tx_out_reference_script_file"),
        ];
        let raw = RawTxOuts::from_arg_matches_mut(matches)?;
        let texts = [
            raw.tx_out,
            raw.tx_out_inline_datum_value,
            raw.tx_out_inline_datum_file,
            raw.tx_out_reference_script_file,
        ];
        let mut placed = at
            .into_iter()
            .zip(texts)
            .map(|(at, texts)| at.into_iter().zip(texts).collect::<Vec<Placed>>());
        let mut next = || placed.next().unwrap_or_default();
        group(next(), next(), next(), next())
            .map(Self)
            .map_err(|message| {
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

fn group(
    tx_outs: Vec<Placed>,
    datum_values: Vec<Placed>,
    datum_files: Vec<Placed>,
    script_files: Vec<Placed>,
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
    type ToDatum = fn(String) -> Datum;
    let datums: [(&str, Vec<Placed>, ToDatum); 2] = [
        ("--tx-out-inline-datum-value", datum_values, Datum::Value),
        ("--tx-out-inline-datum-file", datum_files, |text| {
            Datum::File(text.into())
        }),
    ];
    for (option, arguments, datum) in datums {
        for argument in arguments {
            let (index, text) = owner(option, argument, ("--tx-out", "output"), &places)?;
            if outs[index].inline_datum.replace(datum(text)).is_some() {
                return Err(format!("{option}: output {index} has a datum already"));
            }
        }
    }
    let option = "--tx-out-reference-script-file";
    for argument in script_files {
        let (index, text) = owner(option, argument, ("--tx-out", "output"), &places)?;
        let script = &mut outs[index].reference_script_file;
        if script.replace(text.into()).is_some() {
            return Err(format!("{option}: output {index} has a script already"));
        }
    }
    Ok(outs)
}

/// The index of the owner that the argument belongs to, and the argument without its `INDEX:`.
/// `owners` has the places of the option `owner_option`, `noun` names one of them.
pub(super) fn owner(
    option: &str,
    (place, text): Placed,
    (owner_option, noun): (&str, &str),
    owners: &[usize],
) -> Result<(usize, String), String> {
    if let Some((index, rest)) = text.split_once(':') {
        if !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) {
            return match index.parse() {
                Ok(index) if index < owners.len() => Ok((index, rest.to_owned())),
                _ => Err(format!(
                    "{option}: there is no {noun} {index}; {} are given, counted from 0",
                    owners.len()
                )),
            };
        }
    }
    match owners.iter().rposition(|owner| *owner < place) {
        Some(index) => Ok((index, text)),
        None => Err(format!("{option} has no {owner_option} before it")),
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
            let datum = match out.inline_datum {
                None => String::new(),
                Some(Datum::Value(text)) => format!(" d={text}"),
                Some(Datum::File(path)) => format!(" f={}", path.display()),
            };
            let script = out
                .reference_script_file
                .map_or(String::new(), |path| format!(" s={}", path.display()));
            out.text + &datum + &script
        };
        Ok(cli.outs.0.into_iter().map(show).collect())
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
            ("--fee 5", vec![]),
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
    fn what_is_not_clear_is_refused() {
        for (line, message) in [
            ("-d 1 -o a", "no --tx-out before it"),
            ("-f x -o a", "no --tx-out before it"),
            ("-s x -o a", "no --tx-out before it"),
            ("-d 1", "no --tx-out before it"),
            ("-o a -d 1 -d 2 -o b", "output 0 has a datum already"),
            ("-o a -d 1 -f x", "output 0 has a datum already"),
            ("-o a -o b -d 1 -f 1:x", "output 1 has a datum already"),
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
