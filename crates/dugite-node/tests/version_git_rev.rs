//! `--version` names the commit the binary was built from.

use std::process::Command;

fn output(program: &str, args: &[&str]) -> String {
    let out = Command::new(program)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .output()
        .expect(program);
    assert!(out.status.success(), "{program} {args:?}: {out:?}");
    String::from_utf8(out.stdout).expect("utf8")
}

#[test]
fn version_prints_the_git_commit_of_the_build() {
    let text = output(env!("CARGO_BIN_EXE_dugite-node"), &["--version"]);
    let (first, rev) = text
        .trim_end()
        .split_once("\ngit rev ")
        .unwrap_or_else(|| panic!("no git rev line: {text:?}"));
    assert_eq!(first, concat!("dugite-node ", env!("CARGO_PKG_VERSION")));
    let hash = rev.strip_suffix("-dirty").unwrap_or(rev);
    assert_eq!(hash.len(), 40, "{rev:?}");
    assert_eq!(hash, output("git", &["rev-parse", "HEAD"]).trim());
}
