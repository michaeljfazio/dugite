//! The exit code and the stream of clap's answers, as cardano-node 11.2.4 gives them: 0 and the
//! standard output for the help and the version, 1 and the error output for a wrong command line.

use std::process::Command;

#[test]
fn a_wrong_command_line_ends_with_1_and_help_with_0() {
    for (args, code) in [
        (&["--help"][..], 0),
        (&["--version"], 0),
        (&["run", "--help"], 0),
        (&[], 1),
        (&["bogus"], 1),
        (&["run", "--bogus"], 1),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_dugite-node"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}");
        assert_eq!(out.stdout.is_empty(), code == 1, "{args:?}");
        assert_eq!(out.stderr.is_empty(), code == 0, "{args:?}");
    }
}
