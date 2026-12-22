//! SIGTERM and SIGINT while the node is starting.
//!
//! Until `Node::run` installs its handlers, these signals had their default
//! action. That ends an ordinary process, but the kernel ignores them for process
//! 1, which the node is in a container. A start can take long (the check of every
//! stored block, a ledger replay), and `docker stop` then ended in SIGKILL.
//!
//! Nothing has to be saved: the check of the stored blocks only reads, and a cut
//! that is interrupted is finished by the next start, as after a kill. If nothing
//! was written yet, the clean marker is still there and the next start is a short
//! one.

use tokio::signal::unix::{signal, SignalKind};
use tokio::task::JoinHandle;
use tracing::info;

pub(crate) struct StartupStop(JoinHandle<()>);

impl StartupStop {
    /// From the return of this function on, either signal ends the process with
    /// exit code 0, also while the start blocks the calling thread.
    pub(crate) fn install() -> std::io::Result<Self> {
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        Ok(Self(tokio::spawn(async move {
            tokio::select! {
                _ = term.recv() => info!("SIGTERM received while starting: the node stops"),
                _ = int.recv() => info!("SIGINT received while starting: the node stops"),
            }
            std::process::exit(0);
        })))
    }

    /// The caller listens for both signals itself now.
    pub(crate) fn release(self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash32;
    use dugite_storage::config::ImmutableConfig;
    use dugite_storage::immutable_db::ImmutableDB;
    use std::ffi::OsStr;
    use std::io::{BufRead, BufReader};
    use std::path::Path;
    use std::time::{Duration, Instant};

    const CHILD: &str = "DUGITE_TEST_STARTUP_STOP_CHILD";
    /// The database that the child opens; with `APPEND`, it also stores a block.
    const DATABASE: &str = "DUGITE_TEST_STARTUP_STOP_DATABASE";
    const APPEND: &str = "DUGITE_TEST_STARTUP_STOP_APPEND";

    /// Not a test of its own: the process that the tests below stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn child_that_is_starting() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let _stop = StartupStop::install().unwrap();
        let mut db = std::env::var_os(DATABASE).map(|dir| open(dir.as_ref()));
        if std::env::var_os(APPEND).is_some() {
            append(db.as_mut().unwrap(), 2);
        }
        // Unbuffered, past the capture of the test harness.
        use std::io::Write;
        writeln!(std::io::stderr(), "starting").unwrap();
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(3);
    }

    fn open(dir: &Path) -> ImmutableDB {
        ImmutableDB::open_for_writing_with_config(dir, &ImmutableConfig::default(), 100).unwrap()
    }

    fn append(db: &mut ImmutableDB, n: u8) {
        let hash = Hash32::from_bytes([n; 32]);
        db.append_block(n.into(), n.into(), &hash, b"block", false)
            .unwrap();
    }

    /// Start the child with `envs`, and send it `code` once it is starting.
    fn stop_a_start(code: i32, envs: &[(&str, &OsStr)]) -> std::process::ExitStatus {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "node::startup_stop::tests::child_that_is_starting",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .envs(envs.iter().copied())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        assert!(
            lines.any(|l| l.unwrap().contains("starting")),
            "control: the child runs"
        );
        // SAFETY: `child` was not waited for, so its PID is still its own.
        unsafe { libc::kill(child.id() as libc::pid_t, code) };
        let sent = Instant::now();
        let status = child.wait().unwrap();
        assert!(sent.elapsed() < Duration::from_secs(30));
        status
    }

    #[test]
    fn a_signal_during_a_blocking_start_ends_the_process_cleanly() {
        for code in [libc::SIGTERM, libc::SIGINT] {
            let status = stop_a_start(code, &[]);
            assert_eq!(status.code(), Some(0), "{status}");
        }
    }

    /// However a start ends, by a signal it handles or by a kill: the clean marker
    /// stays if nothing was written, and is gone once a block was.
    #[test]
    fn a_stopped_start_leaves_the_clean_marker_until_the_first_write() {
        for code in [libc::SIGTERM, libc::SIGKILL] {
            for appends in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut db = open(dir.path());
                append(&mut db, 1);
                db.flush().unwrap();
                drop(db);
                let marker = dir.path().join("clean");
                assert!(marker.exists(), "control: a clean stop");
                let mut envs = vec![(DATABASE, dir.path().as_os_str())];
                if appends {
                    envs.push((APPEND, OsStr::new("1")));
                }
                stop_a_start(code, &envs);
                assert_eq!(marker.exists(), !appends, "signal {code}, append {appends}");
            }
        }
    }
}
