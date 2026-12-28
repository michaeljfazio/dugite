//! The real binary refuses to start when users other than the owner and the group have any
//! permission on the VRF signing key file, and only warns when the group has one:
//! `checkVRFFilePermissions`, cardano-node 11.2.4 `Cardano/Node/Run.hs` L882-901.
//!
//! The configuration names genesis files that do not exist, which the node reads after the
//! check. So it always ends with an error, and which one says how far it got.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

const OTHER: &str = "has \"other\" file permissions";
const GROUP: &str = "has \"group\" file permissions";

/// Start the node with a VRF key file of `mode`, through a symbolic link if `linked`, and
/// return everything it printed.
fn start(mode: u32, linked: bool) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let key = path("vrf.skey");
    std::fs::write(&key, "not read").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(mode)).unwrap();
    let named = if linked {
        std::os::unix::fs::symlink(&key, path("link")).unwrap();
        path("link")
    } else {
        key
    };
    run(dir.path(), &named)
}

fn run(dir: &Path, vrf_key: &Path) -> String {
    std::fs::write(
        dir.join("config.json"),
        r#"{"ByronGenesisFile": "b.json", "ShelleyGenesisFile": "s.json",
            "AlonzoGenesisFile": "a.json", "ConwayGenesisFile": "c.json",
            "DijkstraGenesisFile": "d.json"}"#,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_dugite-node"))
        .arg("run")
        .arg("--config")
        .arg(dir.join("config.json"))
        .arg("--topology")
        .arg(dir.join("topology.json"))
        .arg("--database-path")
        .arg(dir.join("db"))
        .arg("--shelley-vrf-key")
        .arg(vrf_key)
        .current_dir(dir)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .output()
        .expect("the node binary");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    // The log can be coloured inside a line, but not inside a message.
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn went_on(output: &str) -> bool {
    output.contains("genesis file not found")
}

#[test]
fn any_permission_for_others_refuses_the_start() {
    for mode in [0o604, 0o602, 0o601, 0o644, 0o666] {
        let output = start(mode, false);
        assert!(output.contains(OTHER), "{mode:o}: {output}");
        assert!(output.contains("vrf.skey"), "{mode:o}: {output}");
        assert!(output.contains("chmod 600"), "{mode:o}: {output}");
        assert!(!went_on(&output), "{mode:o}: {output}");
    }
}

#[test]
fn a_permission_for_the_group_only_warns() {
    for mode in [0o640, 0o620, 0o610, 0o440] {
        let output = start(mode, false);
        assert!(output.contains(GROUP), "{mode:o}: {output}");
        assert!(!output.contains(OTHER), "{mode:o}: {output}");
        assert!(went_on(&output), "{mode:o}: {output}");
    }
}

#[test]
fn a_file_of_the_owner_alone_is_accepted_silently() {
    for mode in [0o600, 0o400, 0o700] {
        let output = start(mode, false);
        assert!(!output.contains("file permissions"), "{mode:o}: {output}");
        assert!(went_on(&output), "{mode:o}: {output}");
    }
}

/// A mounted Kubernetes secret is a symbolic link, whose own mode says nothing.
#[test]
fn the_permissions_are_those_of_the_file_behind_a_link() {
    assert!(start(0o644, true).contains(OTHER));
    let output = start(0o600, true);
    assert!(!output.contains("file permissions"), "{output}");
    assert!(went_on(&output), "{output}");
}

/// `getFileStatus` fails, before anything else is read.
#[test]
fn a_missing_file_refuses_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(dir.path(), &dir.path().join("no-such.skey"));
    assert!(output.contains("no-such.skey"), "{output}");
    assert!(!went_on(&output), "{output}");
}
