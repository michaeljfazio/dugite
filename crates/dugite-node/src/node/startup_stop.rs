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
//!
//! The signal handler itself ends the process. It must not depend on the async
//! runtime: a start can keep every worker thread busy (there is one on a machine
//! with one CPU), and tokio's handler only writes to a socket, ignores it if that
//! fails, and leaves the rest to a worker.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

/// The signals end the process.
static STARTING: AtomicBool = AtomicBool::new(false);

pub(crate) struct StartupStop(());

impl StartupStop {
    /// From the return of this function on, either signal ends the process with
    /// exit code 0, whatever its threads are doing.
    pub(crate) fn install() -> io::Result<Self> {
        STARTING.store(true, Ordering::SeqCst);
        for signal in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: `sigaction` is a plain C struct, for which zeroes are valid.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            // SAFETY: both pointers are valid for the calls, and `on_signal` is
            // async-signal-safe.
            let result = unsafe {
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal, &action, std::ptr::null_mut())
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self(()))
    }

    /// The caller listens for both signals itself now. tokio's handler has taken
    /// the place of ours and still calls it first; it does nothing from here on.
    pub(crate) fn release(self) {
        STARTING.store(false, Ordering::SeqCst);
    }
}

/// Only what is async-signal-safe: no log, no lock, no allocation, and `_exit`
/// instead of `exit`, which would run exit handlers.
extern "C" fn on_signal(_signal: libc::c_int) {
    if STARTING.load(Ordering::SeqCst) {
        const MESSAGE: &[u8] = b"SIGTERM or SIGINT received while starting: the node stops\n";
        // SAFETY: both functions are async-signal-safe, and the buffer is static.
        unsafe {
            libc::write(libc::STDERR_FILENO, MESSAGE.as_ptr().cast(), MESSAGE.len());
            libc::_exit(0);
        }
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
    /// The child's only worker thread is busy.
    const BUSY: &str = "DUGITE_TEST_STARTUP_STOP_BUSY";
    /// The child has started: it listens for SIGTERM itself, and ends with `LISTENED`.
    const RELEASED: &str = "DUGITE_TEST_STARTUP_STOP_RELEASED";
    const LISTENED: i32 = 7;

    /// Not a test of its own: the process that the tests below stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn child_that_is_starting() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let stop = StartupStop::install().unwrap();
        let mut db = std::env::var_os(DATABASE).map(|dir| open(dir.as_ref()));
        if std::env::var_os(APPEND).is_some() {
            append(db.as_mut().unwrap(), 2);
        }
        if std::env::var_os(BUSY).is_some() {
            let (running, is_running) = std::sync::mpsc::channel();
            tokio::spawn(async move {
                running.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(60));
            });
            is_running.recv().unwrap();
        }
        // Unbuffered, past the capture of the test harness.
        use std::io::Write;
        if std::env::var_os(RELEASED).is_some() {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = signal(SignalKind::terminate()).unwrap();
            stop.release();
            writeln!(std::io::stderr(), "starting").unwrap();
            term.recv().await;
            std::process::exit(LISTENED);
        }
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
        assert!(
            sent.elapsed() < Duration::from_secs(30),
            "signal {code} had no effect: {status}"
        );
        status
    }

    #[test]
    fn a_signal_during_a_blocking_start_ends_the_process_cleanly() {
        for code in [libc::SIGTERM, libc::SIGINT] {
            let status = stop_a_start(code, &[]);
            assert_eq!(status.code(), Some(0), "signal {code}: {status}");
        }
    }

    /// The runtime cannot get to the signal: its only worker does not yield.
    #[test]
    fn a_signal_ends_a_start_that_keeps_every_worker_busy() {
        for code in [libc::SIGTERM, libc::SIGINT] {
            let status = stop_a_start(code, &[(BUSY, OsStr::new("1"))]);
            assert_eq!(status.code(), Some(0), "signal {code}: {status}");
        }
    }

    #[test]
    fn a_signal_after_the_start_is_left_to_the_running_node() {
        let status = stop_a_start(libc::SIGTERM, &[(RELEASED, OsStr::new("1"))]);
        assert_eq!(status.code(), Some(LISTENED), "{status}");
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
