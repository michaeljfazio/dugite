//! Signals to the real binary before it has read its configuration. A SIGHUP does
//! not end it; a SIGTERM or SIGINT ends it with exit code 0. The configuration is
//! a FIFO, so the process waits at that point for as long as the test needs. After
//! a SIGHUP it is given an invalid one, so it exits there and never becomes a
//! running node.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The limit on each of the test's two waits.
const LIMIT: Duration = Duration::from_secs(90);

/// The process under test, killed when the test ends in any way.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Open the FIFO to write if a reader has it open or is opening it. Without one
/// this fails at once (ENXIO) instead of waiting.
fn open_for_a_reader(fifo: &Path) -> Option<std::fs::File> {
    match std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo)
    {
        Ok(file) => Some(file),
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => None,
        Err(e) => panic!("opening the FIFO: {e}"),
    }
}

/// Try `step` until it returns something. It must not block.
fn within<T>(limit: Duration, what: &str, mut step: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(value) = step() {
            return value;
        }
        assert!(Instant::now() < deadline, "not within {limit:?}: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The binary, waiting for its configuration: the directory it runs in, the process, and the
/// FIFO's writing end. As long as that is open, the process waits for what is written to it.
fn waiting_for_its_configuration() -> (tempfile::TempDir, Process, std::fs::File) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    let path = std::ffi::CString::new(config.as_os_str().as_bytes()).unwrap();
    // SAFETY: mkfifo(3) with a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);

    let mut command = Command::new(env!("CARGO_BIN_EXE_dugite-node"));
    // A test runner under `nohup` ignores SIGHUP and its children inherit that:
    // the signal would then end no process, whatever the node does.
    // SAFETY: signal(3) is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut node = Process(
        command
            .arg("run")
            .arg("--config")
            .arg(&config)
            .arg("--topology")
            .arg(dir.path().join("topology.json"))
            .arg("--database-path")
            .arg(dir.path().join("db"))
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the node binary"),
    );

    let writer = within(LIMIT, "the process opens its configuration", || {
        let ended = node.0.try_wait().unwrap();
        assert_eq!(ended, None, "ended before it read its configuration");
        open_for_a_reader(&config)
    });
    (dir, node, writer)
}

fn send(node: &Process, signal: libc::c_int) {
    let pid = libc::pid_t::try_from(node.0.id()).unwrap();
    // SAFETY: kill(2) on a child that has not been waited for.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

/// Process 1 of a container gets no signal that it does not listen for, so the default
/// action, which is what a missing handler shows here, would there be no action at all.
#[test]
fn a_stop_before_the_configuration_is_read_ends_the_process_cleanly() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let (_dir, mut node, _writer) = waiting_for_its_configuration();
        send(&node, signal);
        let status = within(LIMIT, &format!("signal {signal} ends the process"), || {
            node.0.try_wait().unwrap()
        });
        assert_eq!(status.code(), Some(0), "signal {signal}: {status}");
    }
}

#[test]
fn a_sighup_before_the_configuration_is_read_does_not_end_the_process() {
    let (dir, mut node, first) = waiting_for_its_configuration();
    let config = dir.path().join("config.json");
    send(&node, libc::SIGHUP);
    drop(first);

    // The signal can interrupt the process while it is still opening the FIFO.
    // It then opens it again, and what was written for the first open is gone:
    // so write for every open until the process has ended.
    let status: ExitStatus = within(LIMIT, "the process ends", || {
        if let Some(mut fifo) = open_for_a_reader(&config) {
            // Fails if the reader has gone in the meantime.
            let _ = fifo.write_all(b"not a configuration");
        }
        node.0.try_wait().unwrap()
    });
    assert_eq!(status.signal(), None, "ended by the signal");
    assert_eq!(status.code(), Some(1), "ended by the invalid configuration");
}
