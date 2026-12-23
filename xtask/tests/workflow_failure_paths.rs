//! The CI steps that used to swallow their own failures (#1872), run as
//! written: the `run:` block is read out of the workflow file and executed with
//! the shell GitHub uses, against missing files or a stub tool.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask/ has a parent")
        .to_path_buf()
}

/// The `run: |` block of the step named `name` in a workflow.
fn run_block(workflow: &str, name: &str) -> String {
    let path = repo_root().join(".github/workflows").join(workflow);
    let text = std::fs::read_to_string(&path).expect("read the workflow");
    let mut lines = text.lines();
    lines
        .find(|l| l.trim() == format!("- name: {name}"))
        .unwrap_or_else(|| panic!("{workflow} has no step named {name:?}"));
    let marker = lines
        .find(|l| l.trim() == "run: |")
        .unwrap_or_else(|| panic!("{workflow}: step {name:?} has no `run: |` block"));
    let indent = marker.len() - marker.trim_start().len();
    let block: Vec<&str> = lines
        .take_while(|l| l.trim().is_empty() || l.len() - l.trim_start().len() > indent)
        .collect();
    assert!(!block.is_empty(), "{workflow}: step {name:?} is empty");
    block.join("\n")
}

/// Run `script` as a workflow step would (`bash -eo pipefail`), in `dir`, with
/// `dir/bin` ahead of the real tools.
fn run_step(dir: &Path, script: &str, env: &[(&str, &str)]) -> Output {
    let path = format!(
        "{}:{}",
        dir.join("bin").display(),
        std::env::var("PATH").expect("PATH")
    );
    Command::new("bash")
        .args(["-eo", "pipefail", "-c", script])
        .current_dir(dir)
        .env("PATH", path)
        .envs(env.iter().copied())
        .output()
        .expect("run bash")
}

fn stub(dir: &Path, tool: &str, body: &str) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).expect("mkdir bin");
    let path = bin.join(tool);
    std::fs::write(&path, format!("#!/usr/bin/env bash\n{body}\n")).expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn touch(path: PathBuf) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, "x").expect("write");
}

fn assert_exit(out: &Output, ok: bool, case: &str) {
    assert_eq!(
        out.status.success(),
        ok,
        "{case}: exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn package_script(workflow: &str) -> String {
    run_block(workflow, "Package binaries")
        .replace("${{ matrix.target }}", "t")
        .replace("${{ matrix.artifact }}", "artifact")
}

#[test]
fn packaging_fails_without_a_binary() {
    for (workflow, others) in [
        ("ci.yml", &[][..]),
        ("release.yml", &["config/c", "README.md", "LICENSE"][..]),
    ] {
        let script = package_script(workflow);
        let needed: Vec<&str> = [
            "target/t/release/dugite-node",
            "target/t/release/dugite-cli",
        ]
        .into_iter()
        .chain(others.iter().copied())
        .collect();

        // Every input present, then each one missing in turn.
        for missing in std::iter::once(None).chain(needed.iter().map(Some)) {
            let tmp = tempfile::tempdir().expect("tempdir");
            for file in needed.iter().filter(|f| Some(*f) != missing) {
                touch(tmp.path().join(file));
            }
            let out = run_step(tmp.path(), &script, &[]);
            assert_exit(
                &out,
                missing.is_none(),
                &format!("{workflow} without {missing:?}"),
            );
        }
    }
}

#[test]
fn dependabot_rejection_fails_when_auto_merge_cannot_be_turned_off() {
    let script = run_block(
        "dependabot-auto-merge.yml",
        "Gate auto-merge (runs on every event; rejects revoke it)",
    );
    // An update type that is always rejected.
    let env = [
        ("UPDATE_TYPE", "version-update:semver-major"),
        ("ECOSYSTEM", "cargo"),
        ("PR_URL", "https://example.invalid/pr/1"),
        ("HEAD_SHA", "0"),
    ];
    // (disable-auto exit, `autoMergeRequest == null` output, view exit, pass)
    for (disable, absent, view, ok) in [
        (0, "false", 0, true),
        (1, "true", 0, true),
        (1, "false", 0, false),
        (1, "", 1, false),
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        stub(
            tmp.path(),
            "gh",
            &format!(
                "case \"$2\" in merge) exit {disable};; view) echo '{absent}'; exit {view};; \
                 *) exit 9;; esac"
            ),
        );
        let out = run_step(tmp.path(), &script, &env);
        assert_exit(&out, ok, &format!("disable={disable} absent={absent}"));
    }
}

/// `scripts/ci/cargo-audit-strict.sh` over a stub `cargo` that prints `text`
/// for the audit run and `json` for the report run.
fn audit(text: &str, text_exit: i32, json: &str) -> Output {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("text"), text).expect("write");
    std::fs::write(tmp.path().join("json"), json).expect("write");
    stub(
        tmp.path(),
        "cargo",
        &format!("case \"$*\" in *--json*) cat json;; *) cat text >&2; exit {text_exit};; esac"),
    );
    let script = repo_root().join("scripts/ci/cargo-audit-strict.sh");
    run_step(tmp.path(), &format!("{} Cargo.lock", script.display()), &[])
}

#[test]
fn the_audit_fails_on_what_deny_warnings_leaves_open() {
    let clean = r#"{"vulnerabilities":{"count":0},"warnings":{}}"#;
    assert_exit(&audit("Scanning\n", 0, clean), true, "clean");
    assert_exit(
        &audit("error: 1 vulnerability\n", 1, clean),
        false,
        "vulnerable",
    );

    for line in [
        "warning: couldn't update crates.io index: network",
        "warning: couldn't open crates.io index: missing",
        "error: couldn't check if the package is yanked: missing",
    ] {
        assert_exit(&audit(line, 0, clean), false, line);
    }

    let notice = r#"{"warnings":{"notice":[{"advisory":{"id":"RUSTSEC-0000-0000"},
        "package":{"name":"p","version":"1.0.0"}}]}}"#;
    let out = audit("Scanning\n", 0, notice);
    assert_exit(&out, false, "notice");
    assert!(String::from_utf8_lossy(&out.stderr).contains("RUSTSEC-0000-0000 p 1.0.0"));

    for report in ["", "not json", "{}"] {
        assert_exit(&audit("Scanning\n", 0, report), false, "unreadable report");
    }
}

/// Without `--workspace` cargo takes the default members only, which leaves out
/// `xtask`: its clippy lints, and every member's doc tests, went unchecked.
#[test]
fn every_workspace_wide_cargo_command_covers_every_member() {
    const WIDE: [&str; 4] = [
        "cargo build",
        "cargo clippy",
        "cargo test",
        "cargo nextest run",
    ];
    // What names its own targets is not meant to cover the workspace.
    const NARROW: [&str; 4] = [" -p ", "--manifest-path", "--bin ", " -p\""];

    let mut seen = Vec::new();
    for file in [
        ".github/workflows/ci.yml",
        "scripts/ci/clippy-sarif.sh",
        ".githooks/pre-commit",
        "justfile",
    ] {
        let text = std::fs::read_to_string(repo_root().join(file)).expect(file);
        let joined = text.replace("\\\n", " ");
        for line in joined.lines() {
            let line = line.trim().trim_start_matches("run: ");
            let Some(command) = WIDE.iter().find(|c| line.starts_with(**c)) else {
                continue;
            };
            if NARROW.iter().any(|n| line.contains(n)) {
                continue;
            }
            assert!(line.contains("--workspace"), "{file}: {line}");
            seen.push((file, *command));
        }
    }
    for expected in [
        (".github/workflows/ci.yml", "cargo build"),
        (".github/workflows/ci.yml", "cargo clippy"),
        (".github/workflows/ci.yml", "cargo nextest run"),
        (".github/workflows/ci.yml", "cargo test"),
        ("scripts/ci/clippy-sarif.sh", "cargo clippy"),
        (".githooks/pre-commit", "cargo build"),
        ("justfile", "cargo build"),
        ("justfile", "cargo clippy"),
        ("justfile", "cargo nextest run"),
        ("justfile", "cargo test"),
    ] {
        assert!(seen.contains(&expected), "no {expected:?} was checked");
    }

    let ci = std::fs::read_to_string(repo_root().join(".github/workflows/ci.yml")).expect("ci.yml");
    assert!(
        ci.contains("cargo test --workspace --doc"),
        "CI must run the doc tests, which nextest does not"
    );
}
