//! The real binary compares its limit on open files with its configuration and
//! raises it, or accepts fewer connections, before it opens a listener. It is given
//! a storage profile that does not exist, so it ends right after that and never
//! becomes a running node.
#![cfg(unix)]

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

/// The output of the binary, started with the given soft and hard limit.
fn start(soft: libc::rlim_t, hard: libc::rlim_t) -> String {
    start_with(soft, hard, "db", &["--storage-profile", "none"])
}

/// The binary has to end by itself: `args` or `db`, the database's path, must stop it.
fn start_with(soft: libc::rlim_t, hard: libc::rlim_t, db: &str, args: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/preview/config.json");
    let topology = r#"{"localRoots": [], "publicRoots": []}"#;
    std::fs::write(dir.path().join("topology.json"), topology).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_dugite-node"));
    // SAFETY: setrlimit(2) is async-signal-safe and reads the struct it is given.
    unsafe {
        command.pre_exec(move || {
            let limit = libc::rlimit {
                rlim_cur: soft,
                rlim_max: hard,
            };
            match libc::setrlimit(libc::RLIMIT_NOFILE, &limit) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        });
    }
    let output = command
        .arg("run")
        .args(args)
        .arg("--config")
        .arg(config)
        .arg("--topology")
        .arg(dir.path().join("topology.json"))
        .arg("--database-path")
        .arg(dir.path().join(db))
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .current_dir(dir.path())
        .output()
        .expect("the node binary");
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text).into_owned();
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(!dir.path().join(db).exists(), "it went on: {text}");
    text
}

/// What the node says of its accept limit, started with this hard limit.
fn lowered(hard: libc::rlim_t) -> String {
    let text = start(200, hard);
    let warning = text
        .lines()
        .find(|line| line.contains("accepts fewer inbound connections than configured"))
        .unwrap_or_else(|| panic!("no warning: {text}"));
    let needed = if cfg!(feature = "io-uring") {
        3806
    } else {
        2626
    };
    let numbers = format!("limit={hard} hard_limit={hard} needed={needed} accept_limit=");
    assert!(warning.contains(&numbers), "{warning}");
    let advice = format!("raise the hard limit on open files to at least {needed}");
    assert!(warning.contains(&advice), "{warning}");
    warning.split(&numbers).nth(1).unwrap().to_owned()
}

#[test]
fn the_node_raises_its_limit_at_startup() {
    let text = start(300, 4000);
    assert!(text.contains("Raised the limit on open files"), "{text}");
    assert!(text.contains("before=300 now=4000 needed="), "{text}");
    assert!(!text.contains("accept_limit"), "{text}");
}

/// The metrics port is bound before the database is opened, whose check can take
/// long, and the limit is raised before both. A port that is taken ends the start
/// between the two. The database's path cannot be created, so that a start that does
/// not notice the port ends too, and does not become a running node.
#[test]
fn the_limit_is_raised_before_the_metrics_port_and_the_database_are_opened() {
    // The very address the node binds: macOS lets it bind 127.0.0.1 next to 0.0.0.0.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let args = [
        "--require-metrics",
        "--metrics-host",
        "127.0.0.1",
        "--metrics-port",
        &port,
    ];
    let text = start_with(300, 4000, "topology.json/db", &args);
    let at = |line: &str| {
        text.find(line)
            .unwrap_or_else(|| panic!("no {line:?}: {text}"))
    };
    assert!(at("Raised the limit on open files") < at("Metrics port in use"));
    at(&format!(
        "Metrics server failed to bind 127.0.0.1, port {port}"
    ));
}

#[test]
fn a_high_limit_changes_nothing() {
    let text = start(4000, 4000);
    assert!(text.contains("Open files"), "{text}");
    assert!(!text.contains("limit on open files"), "{text}");
    assert!(!text.contains("accept_limit"), "{text}");
}

#[test]
fn a_hard_limit_of_1024_lowers_the_accept_limit() {
    let (hard, soft) = if cfg!(feature = "io-uring") {
        (48, 36)
    } else {
        (111, 83)
    };
    let expected = format!(
        "{hard} accept_limit_configured=512 accept_soft_limit={soft} accept_soft_limit_configured=384"
    );
    let warning = lowered(1024);
    assert!(warning.starts_with(&expected), "{warning}");
}

#[test]
fn a_hard_limit_of_256_lowers_the_accept_limit_to_the_floor() {
    let expected =
        "16 accept_limit_configured=512 accept_soft_limit=12 accept_soft_limit_configured=384";
    let warning = lowered(256);
    assert!(warning.starts_with(expected), "{warning}");
}
