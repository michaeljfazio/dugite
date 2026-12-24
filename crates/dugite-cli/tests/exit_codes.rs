//! The exit code and the stream of clap's answers, as cardano-cli 11.7.0.0 gives them: 0 and the
//! standard output for the help and the version, 1 and the error output for a wrong command line. A
//! command without its subcommand is a wrong command line, although the answer is the help.

use std::process::Command;

#[test]
fn a_wrong_command_line_ends_with_1_and_help_with_0() {
    for (args, code) in [
        (&["--help"][..], 0),
        (&["--version"], 0),
        (&["latest", "stake-address", "--help"], 0),
        (&[], 1),
        (&["bogus"], 1),
        (&["latest"], 1),
        (&["latest", "stake-address"], 1),
        (&["latest", "stake-address", "key-hash"], 1),
        (&["latest", "stake-address", "key-hash", "--bogus"], 1),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}");
        assert_eq!(out.stdout.is_empty(), code == 1, "{args:?}");
        assert_eq!(out.stderr.is_empty(), code == 0, "{args:?}");
    }
}
