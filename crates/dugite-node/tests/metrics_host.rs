//! The address the real binary takes for its metrics server, and what it says of
//! it. It is given a storage profile that does not exist, so it ends right after
//! that and never becomes a running node.

use std::path::Path;
use std::process::Command;

/// The line about the metrics server in the log of the binary, started with the
/// shipped preview configuration, which has `PrometheusSimple suffix 127.0.0.1`.
fn metrics_line(argument: Option<&str>, environment: Option<&str>) -> String {
    let dir = tempfile::tempdir().unwrap();
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/preview/config.json");
    let topology = r#"{ "localRoots": [], "publicRoots": [] }"#;
    std::fs::write(dir.path().join("topology.json"), topology).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_dugite-node"));
    command
        .args(["run", "--storage-profile", "none", "--config"])
        .arg(config)
        .arg("--topology")
        .arg(dir.path().join("topology.json"))
        .arg("--database-path")
        .arg(dir.path().join("db"))
        .env_remove("RUST_LOG")
        .env_remove("DUGITE_METRICS_HOST")
        .env("NO_COLOR", "1")
        .current_dir(dir.path());
    if let Some(host) = argument {
        command.args(["--metrics-host", host]);
    }
    if let Some(host) = environment {
        command.env("DUGITE_METRICS_HOST", host);
    }
    let output = command.output().expect("the node binary");
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text).into_owned();
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(!dir.path().join("db").exists(), "it went on: {text}");
    let line = text.lines().find(|line| line.contains("Metrics"));
    line.unwrap_or_else(|| panic!("no line: {text}")).to_owned()
}

#[test]
fn the_node_says_where_its_metrics_server_listens() {
    let line = metrics_line(None, None);
    assert!(line.contains("host=127.0.0.1 port=12796"), "{line}");
    assert!(line.contains("for this host only"), "{line}");
    assert!(line.contains("needs another --metrics-host"), "{line}");

    // As in the container image.
    let line = metrics_line(None, Some("0.0.0.0"));
    assert!(line.contains("host=0.0.0.0 port=12796"), "{line}");
    assert!(!line.contains("for this host only"), "{line}");

    let line = metrics_line(Some("127.0.0.2"), Some("0.0.0.0"));
    assert!(line.contains("host=127.0.0.2 port=12796"), "{line}");
}
