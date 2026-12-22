//! SIGTERM and SIGINT while the node is starting.
//!
//! Until `Node::run` installs its handlers, these signals had their default
//! action. That ends an ordinary process, but the kernel ignores them for process
//! 1, which the node is in a container. A start can take long (the check of every
//! stored block, a ledger replay), and `docker stop` then ended in SIGKILL.
//!
//! Nothing has to be saved: the check of the stored blocks only reads, and a cut
//! that is interrupted is finished by the next start, as after a kill.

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
    use std::io::{BufRead, BufReader};
    use std::time::{Duration, Instant};

    const CHILD: &str = "DUGITE_TEST_STARTUP_STOP_CHILD";

    /// Not a test of its own: the process that the test below stops.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn child_that_is_starting() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let _stop = StartupStop::install().unwrap();
        // Unbuffered, past the capture of the test harness.
        use std::io::Write;
        writeln!(std::io::stderr(), "starting").unwrap();
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(3);
    }

    #[test]
    fn a_signal_during_a_blocking_start_ends_the_process_cleanly() {
        for code in [libc::SIGTERM, libc::SIGINT] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "node::startup_stop::tests::child_that_is_starting",
                    "--nocapture",
                ])
                .env(CHILD, "1")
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
            assert_eq!(status.code(), Some(0), "{status}");
            assert!(sent.elapsed() < Duration::from_secs(30));
        }
    }
}
