//! `scripts/ci/advisory-owners.sh`: every ignored advisory has an owner issue
//! that is still open, and an unreachable GitHub is not read as a closed issue.
//!
//! `gh` is replaced by a stub, so nothing here reaches the network.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask/ has a parent")
        .to_path_buf()
}

/// Runs the script with `gh` replaced by the shell commands in `gh`.
fn run(args: &[&str], gh: &str, envs: &[(&str, &str)]) -> (bool, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let stub = dir.path().join("gh");
    std::fs::write(&stub, format!("#!/bin/sh\n{gh}\n")).expect("write stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").expect("PATH")
    );
    let out = Command::new("bash")
        .arg(repo_root().join("scripts/ci/advisory-owners.sh"))
        .args(args)
        .current_dir(repo_root())
        .env("PATH", path)
        .env_remove("ADVISORY_OWNERS_REQUIRE_ANSWER")
        .envs(envs.iter().copied())
        .output()
        .expect("run bash");
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

/// Runs the offline check over `text` in place of the committed file.
fn offline(text: &str) -> (bool, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("audit.toml");
    std::fs::write(&file, text).expect("write");
    run(
        &["--offline", file.to_str().expect("utf-8 path")],
        "exit 99",
        &[],
    )
}

const OWNED: &str = "[advisories]\nignore = [\n    # reason\n    \
    # Owner: https://github.com/michaeljfazio/dugite/issues/1\n    \"RUSTSEC-2000-0001\",\n]\n";

#[test]
fn the_committed_list_names_an_owner_for_every_entry() {
    let (ok, out) = run(&["--offline"], "exit 99", &[]);
    assert!(ok, "{out}");
}

#[test]
fn an_entry_without_an_owner_fails() {
    assert!(offline(OWNED).0, "{}", offline(OWNED).1);
    for (what, text) in [
        (
            "no comment",
            OWNED.replace(
                "    # Owner: https://github.com/michaeljfazio/dugite/issues/1\n",
                "",
            ),
        ),
        (
            "another repository",
            OWNED.replace("michaeljfazio", "other"),
        ),
        (
            "the owner of the entry before",
            OWNED.replace("0001\",\n", "0001\",\n    \"RUSTSEC-2000-0002\",\n"),
        ),
        (
            "a blank line in between",
            OWNED.replace("issues/1\n", "issues/1\n\n"),
        ),
        (
            "two entries on one line",
            OWNED.replace("0001\",", "0001\", \"RUSTSEC-2000-0002\","),
        ),
        (
            "an inline list",
            "ignore = [\"RUSTSEC-2000-0001\"]\n".to_string(),
        ),
        ("no list", "[advisories]\n".to_string()),
    ] {
        let (ok, out) = offline(&text);
        assert!(!ok, "{what} passed: {out}");
    }
}

#[test]
fn only_an_open_issue_owns_an_advisory() {
    let (ok, out) = run(&[], "echo 'open issue'", &[]);
    assert!(ok, "{out}");
    for gh in [
        "echo 'closed issue'",
        "echo 'open pull-request'",
        "echo 'gh: Not Found (HTTP 404)' >&2; exit 1",
    ] {
        let (ok, out) = run(&[], gh, &[]);
        assert!(!ok, "`{gh}` passed: {out}");
        assert!(out.contains("::error::"), "{out}");
    }
}

#[test]
fn an_unreachable_github_warns_and_fails_only_when_an_answer_is_required() {
    let gh = "echo 'error connecting to api.github.com' >&2; exit 1";
    let (ok, out) = run(&[], gh, &[]);
    assert!(ok, "{out}");
    assert!(out.contains("::warning::not checked"), "{out}");
    let (ok, out) = run(&[], gh, &[("ADVISORY_OWNERS_REQUIRE_ANSWER", "1")]);
    assert!(!ok, "{out}");
}
