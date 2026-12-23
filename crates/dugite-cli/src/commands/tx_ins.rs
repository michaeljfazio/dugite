//! `--tx-in` and the options of the script that locks the input.
//!
//! They belong to the `--tx-in` before them, as in cardano-cli and as the options of a `--tx-out`
//! do. A redeemer that points to another input makes a transaction that no node takes.

use super::tx_outs::{owner, Placed};
use clap::{ArgMatches, Args, Command, FromArgMatches};
use std::path::PathBuf;

#[derive(Args, Debug)]
struct RawTxIns {
    /// Transaction inputs (format: tx_hash#index)
    #[arg(long, num_args = 1..)]
    tx_in: Vec<String>,
    /// Plutus script that locks the --tx-in before it, a text envelope.
    ///
    /// The input needs its redeemer and execution units too, and its datum: only a PlutusV3 script
    /// can do without one. `INDEX:FILE` names the input,
    /// counted from 0 in the order of the command line.
    #[arg(long, value_name = "[INDEX:]FILE")]
    tx_in_script_file: Vec<String>,
    /// Datum of the --tx-in before it, as a file in the detailed JSON schema: `{"int": 42}`.
    ///
    /// `INDEX:FILE` names the input.
    #[arg(long, value_name = "[INDEX:]FILE")]
    tx_in_datum_file: Vec<String>,
    /// The output that the --tx-in before it spends has its datum inline.
    #[arg(
        long,
        num_args = 0,
        action = clap::ArgAction::Append,
        default_missing_value = "true",
        value_name = "PRESENT"
    )]
    tx_in_inline_datum_present: Vec<String>,
    /// Redeemer of the --tx-in before it, in the same schema as the datum.
    ///
    /// `INDEX:FILE` names the input.
    #[arg(long, value_name = "[INDEX:]FILE")]
    tx_in_redeemer_file: Vec<String>,
    /// Execution units budget of the --tx-in before it, `mem,steps` (e.g. `1000000,500000000`), or
    /// `(steps,mem)` as in cardano-cli.
    ///
    /// `INDEX:MEM,STEPS` names the input.
    #[arg(long, value_name = "[INDEX:]MEM,STEPS")]
    tx_in_execution_units: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScriptArgs {
    pub script_file: PathBuf,
    pub datum: Datum,
    pub redeemer_file: PathBuf,
    /// `mem,steps` or `(steps,mem)`
    pub execution_units: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Datum {
    File(PathBuf),
    /// In the output that is spent
    Inline,
    NotGiven,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TxIn {
    /// `tx_hash#index`
    pub text: String,
    pub script: Option<ScriptArgs>,
}

#[derive(Debug)]
pub(crate) struct TxIns(pub Vec<TxIn>);

impl Args for TxIns {
    fn augment_args(command: Command) -> Command {
        RawTxIns::augment_args(command)
    }

    fn augment_args_for_update(command: Command) -> Command {
        RawTxIns::augment_args_for_update(command)
    }
}

impl FromArgMatches for TxIns {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        let places =
            |id: &str| -> Vec<usize> { matches.indices_of(id).into_iter().flatten().collect() };
        let inputs = places("tx_in");
        let at = [
            places("tx_in_script_file"),
            places("tx_in_datum_file"),
            places("tx_in_redeemer_file"),
            places("tx_in_execution_units"),
            places("tx_in_inline_datum_present"),
        ];
        let raw = RawTxIns::from_arg_matches_mut(matches)?;
        let texts = [
            raw.tx_in_script_file,
            raw.tx_in_datum_file,
            raw.tx_in_redeemer_file,
            raw.tx_in_execution_units,
            raw.tx_in_inline_datum_present,
        ];
        let mut placed = at
            .into_iter()
            .zip(texts)
            .map(|(at, texts)| at.into_iter().zip(texts).collect());
        let options = [(); 5].map(|()| placed.next().unwrap_or_default());
        group(raw.tx_in, &inputs, options)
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

const OPTIONS: [&str; 5] = [
    "--tx-in-script-file",
    "--tx-in-datum-file",
    "--tx-in-redeemer-file",
    "--tx-in-execution-units",
    "--tx-in-inline-datum-present",
];

/// `options` in the order of [`OPTIONS`].
fn group(
    tx_ins: Vec<String>,
    places: &[usize],
    options: [Vec<Placed>; 5],
) -> Result<Vec<TxIn>, String> {
    let mut scripts: Vec<[Option<String>; 5]> = vec![Default::default(); tx_ins.len()];
    for (slot, (option, arguments)) in OPTIONS.into_iter().zip(options).enumerate() {
        for argument in arguments {
            let (index, text) = owner(option, argument, ("--tx-in", "input"), places)?;
            if scripts[index][slot].replace(text).is_some() {
                return Err(format!(
                    "{option}: input {index} has one already; each belongs to the --tx-in before it"
                ));
            }
        }
    }
    let ins = tx_ins.into_iter().zip(scripts).enumerate();
    ins.map(|(index, (text, script))| {
        let script = match script {
            [None, None, None, None, None] => None,
            [_, Some(_), _, _, Some(_)] => {
                return Err(format!(
                    "input {index} ({text}) has --tx-in-datum-file and --tx-in-inline-datum-present"
                ));
            }
            [Some(script), datum, Some(redeemer), Some(units), inline] => Some(ScriptArgs {
                script_file: script.into(),
                datum: match (datum, inline) {
                    (Some(file), _) => Datum::File(file.into()),
                    (None, Some(_)) => Datum::Inline,
                    (None, None) => Datum::NotGiven,
                },
                redeemer_file: redeemer.into(),
                execution_units: units,
            }),
            [script, _, redeemer, units, _] => {
                let missing: Vec<&str> = [(0, script), (2, redeemer), (3, units)]
                    .into_iter()
                    .filter_map(|(option, text)| text.is_none().then_some(OPTIONS[option]))
                    .collect();
                return Err(format!(
                    "input {index} ({text}) needs {} too",
                    missing.join(", ")
                ));
            }
        };
        Ok(TxIn { text, script })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser, Debug)]
    struct Cli {
        #[command(flatten)]
        ins: TxIns,
        #[arg(long = "fee")]
        _fee: Option<u64>,
    }

    /// `w1` stands for the four options with the values `s1`, `d1`, `r1` and `1,1`.
    fn parse(line: &str) -> Result<Vec<String>, String> {
        let mut words = vec!["test".to_string()];
        for word in line.split_whitespace() {
            match word {
                "-i" => words.push("--tx-in".into()),
                "-s" | "-d" | "-r" | "-u" | "-p" => {
                    let at = ["-s", "-d", "-r", "-u", "-p"]
                        .iter()
                        .position(|o| *o == word);
                    words.push(OPTIONS[at.unwrap()].into());
                }
                word => match word.split_once('w') {
                    Some((index, n)) => {
                        let values = ["s", "d", "r", ""].map(|kind| format!("{index}{kind}{n}"));
                        for (option, value) in OPTIONS.into_iter().zip(values) {
                            words.extend([option.to_string(), value]);
                        }
                    }
                    None => words.push(word.into()),
                },
            }
        }
        let cli = Cli::try_parse_from(words).map_err(|error| error.to_string())?;
        let show = |tx_in: TxIn| match tx_in.script {
            None => tx_in.text,
            Some(script) => format!(
                "{} {} {} {} {}",
                tx_in.text,
                script.script_file.display(),
                match script.datum {
                    Datum::File(path) => path.display().to_string(),
                    Datum::Inline => "inline".into(),
                    Datum::NotGiven => "none".into(),
                },
                script.redeemer_file.display(),
                script.execution_units
            ),
        };
        Ok(cli.ins.0.into_iter().map(show).collect())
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
            ("--fee 5", vec![]),
        ] {
            assert_eq!(parse(line).unwrap(), expected, "{line}");
        }
    }

    #[test]
    fn an_index_names_the_input() {
        for (line, expected) in [
            ("-i a -i b 0:w1", vec!["a s1 d1 r1 1", "b"]),
            ("1:w2 0:w1 -i a -i b", vec!["a s1 d1 r1 1", "b s2 d2 r2 2"]),
        ] {
            assert_eq!(parse(line).unwrap(), expected, "{line}");
        }
    }

    #[test]
    fn what_is_not_clear_or_not_complete_is_refused() {
        for (line, message) in [
            ("w1 -i a", "--tx-in-script-file has no --tx-in before it"),
            ("-i a w1 w2 -i b", "input 0 has one already"),
            (
                "-i a w1 -d d2",
                "--tx-in-datum-file: input 0 has one already",
            ),
            ("-i a -i b -s s1 -s s2", "input 1 has one already"),
            ("-i a 1:w1", "there is no input 1"),
            ("-i a -s s -i b -d d -r r -u 1", "input 0 (a) needs"),
            (
                "-i a w1 -p",
                "(a) has --tx-in-datum-file and --tx-in-inline-datum-present",
            ),
            ("-i a -p", "(a) needs --tx-in-script-file, --tx-in-red"),
            ("-i a -s s -p -p -r r -u 1", "input 0 has one already"),
            (
                "-p -i a",
                "--tx-in-inline-datum-present has no --tx-in before it",
            ),
            ("-i a -s s -d d -u 1", "(a) needs --tx-in-redeemer-file too"),
            (
                "-i a -s s -d d -r r",
                "(a) needs --tx-in-execution-units too",
            ),
            ("-i a -d d -r r -u 1", "(a) needs --tx-in-script-file too"),
            (
                "-i a -u 1",
                "(a) needs --tx-in-script-file, --tx-in-redeemer-file too",
            ),
        ] {
            let error = parse(line).unwrap_err();
            assert!(error.contains(message), "{line}: {error}");
        }
    }
}
