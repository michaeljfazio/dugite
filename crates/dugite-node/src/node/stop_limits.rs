//! How long a stop may take.
//!
//! What supervises the node gives it 300 s before a SIGKILL: the systemd units, the Helm
//! chart, and Docker as the docs start it. The node's own limits stay below that. They end
//! a stop that is stuck, not one that is slow: while a save or the startup replay gets on,
//! none of them runs out.
//!
//! A SIGKILL during the last save costs no data. The ChainDB is closed by then, and the
//! save writes beside the old snapshot and renames.

use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

use crate::metrics::NodeMetrics;

/// The run loop has to end within this time after a signal or a halt, or a watchdog
/// exits the process: a wedged node once ignored SIGTERM for 1h42m, and a SIGKILL then
/// risks the databases. Override via `DUGITE_SHUTDOWN_DEADLINE_SECS`.
pub(super) const LOOP_BREAK: Duration = Duration::from_secs(90);
/// All peer connections, closed in parallel.
pub(super) const PEERS: Duration = Duration::from_secs(10);
/// The flush of the ChainDB, and the snapshot worker's save under way.
pub(super) const FLUSH: Duration = Duration::from_secs(30);
/// The last ledger snapshot, without a sign of progress.
pub(super) const SAVE: Duration = Duration::from_secs(120);
/// The blocking tasks that are left when the node has stopped.
const LEFTOVERS: Duration = Duration::from_secs(30);

/// `Node::run` has returned. The process now ends within [`LEFTOVERS`], and at once on
/// a SIGTERM or SIGINT, with exit code 0 if the node stopped cleanly and 1 if not. The
/// async runtime waits for its blocking tasks without a limit, and nothing listens for
/// signals any more.
///
/// The last save has ended before. Only the snapshot worker's can still be under way, if
/// it took longer than the stop waits for it: the limit does not run while it writes.
pub(crate) fn end_process(cleanly: bool) {
    #[cfg(unix)]
    super::startup_stop::stopped(cleanly);
    std::thread::spawn(move || {
        wait_until_unchanged(LEFTOVERS, dugite_ledger::state::save_progress);
        // Not to the log: its writer has ended with the node.
        eprintln!(
            "The node has stopped, but a task of it has not ended within {} s: ending the process",
            LEFTOVERS.as_secs()
        );
        std::process::exit(i32::from(!cleanly));
    });
}

/// As [`until_unchanged`], without an async runtime.
fn wait_until_unchanged<T: PartialEq>(limit: Duration, sign: impl Fn() -> T) {
    let (mut last, mut since) = (sign(), std::time::Instant::now());
    while since.elapsed() < limit {
        std::thread::sleep(limit.min(Duration::from_millis(500)));
        let now = sign();
        if now != last {
            (last, since) = (now, std::time::Instant::now());
        }
    }
}

/// `TimeoutStopSec` in `deploy/`, `terminationGracePeriodSeconds` in the chart,
/// `--stop-timeout` in the docs.
#[cfg(test)]
const SUPERVISOR_LIMIT: Duration = Duration::from_secs(300);

/// Returns once the node has not got on for `limit`: no replayed block, no finished step
/// of the startup replay, and no byte of a ledger snapshot or of the UTxO store's runs.
pub(super) async fn until_stuck(limit: Duration, metrics: Arc<NodeMetrics>) {
    until_unchanged(limit, || {
        (
            metrics
                .last_progress_at
                .load(std::sync::atomic::Ordering::Relaxed),
            dugite_ledger::state::save_progress(),
        )
    })
    .await;
}

async fn until_unchanged<T: PartialEq>(limit: Duration, sign: impl Fn() -> T) {
    let (mut last, mut since) = (sign(), Instant::now());
    while since.elapsed() < limit {
        tokio::time::sleep(limit.min(Duration::from_secs(1))).await;
        let now = sign();
        if now != last {
            (last, since) = (now, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A save of 400 s that gets on every 80 s is left alone, and the limit runs from
    /// its last sign of life.
    #[tokio::test(start_paused = true)]
    async fn the_limit_runs_from_the_last_progress() {
        let start = Instant::now();
        until_unchanged(LOOP_BREAK, || start.elapsed().as_secs().min(400) / 80).await;
        let took = start.elapsed();
        assert!(took >= Duration::from_secs(400) + LOOP_BREAK, "{took:?}");
        assert!(took <= Duration::from_secs(402) + LOOP_BREAK, "{took:?}");

        let start = Instant::now();
        until_unchanged(LOOP_BREAK, || 0).await;
        let took = start.elapsed();
        assert!(took >= LOOP_BREAK, "{took:?}");
        assert!(took <= LOOP_BREAK + Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn a_save_that_gets_on_is_not_cut_by_the_end_of_the_process() {
        let start = std::time::Instant::now();
        let limit = Duration::from_secs(1);
        // Gets on every 0.7 s, for 3.5 s.
        wait_until_unchanged(limit, || start.elapsed().as_millis().min(3500) / 700);
        assert!(start.elapsed() >= Duration::from_millis(3500) + limit / 2);
    }

    const CHILD: &str = "DUGITE_TEST_LEFTOVER_CHILD";

    /// Not a test of its own: a node that has stopped and left a blocking task.
    #[test]
    fn child_with_a_blocking_task_left() {
        let Ok(result) = std::env::var(CHILD) else {
            return;
        };
        #[cfg(unix)]
        super::super::startup_stop::StartupStop::install()
            .unwrap()
            .release();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let (running, is_running) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                running.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(600));
            });
            is_running.await.unwrap();
            end_process(result == "ok");
        });
        // Unbuffered, past the capture of the test harness.
        use std::io::Write;
        writeln!(std::io::stderr(), "stopped").unwrap();
        drop(runtime);
        std::process::exit(9);
    }

    /// The exit code of the child, what it wrote after it had stopped, and how long it
    /// lived from there. `signal` is sent to it then.
    fn end_of_child(result: &str, signal: Option<i32>) -> (Option<i32>, String, Duration) {
        use std::io::{BufRead, BufReader, Read};
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "node::stop_limits::tests::child_with_a_blocking_task_left",
                "--nocapture",
            ])
            .env(CHILD, result)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while !line.contains("stopped") {
            line.clear();
            assert_ne!(stderr.read_line(&mut line).unwrap(), 0, "no child");
        }
        let stopped = std::time::Instant::now();
        #[cfg(unix)]
        if let Some(signal) = signal {
            // SAFETY: `child` was not waited for, so its PID is still its own.
            unsafe { libc::kill(child.id() as libc::pid_t, signal) };
        }
        while child.try_wait().unwrap().is_none() {
            if stopped.elapsed() > 2 * LEFTOVERS {
                child.kill().unwrap();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let took = stopped.elapsed();
        let mut rest = String::new();
        stderr.read_to_string(&mut rest).unwrap();
        (child.wait().unwrap().code(), rest, took)
    }

    #[test]
    fn a_stopped_node_ends_although_a_blocking_task_does_not() {
        let children = [("ok", 0), ("error", 1)]
            .map(|(result, code)| (code, std::thread::spawn(move || end_of_child(result, None))));
        for (code, child) in children {
            let (exited, rest, took) = child.join().unwrap();
            assert_eq!(exited, Some(code), "after {took:?}: {rest}");
            assert!(took >= LEFTOVERS - Duration::from_secs(1), "{took:?}");
            assert_eq!(
                rest.matches("has not ended within 30 s").count(),
                1,
                "{rest}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_ends_a_stopped_node_at_once() {
        for signal in [libc::SIGTERM, libc::SIGINT] {
            for (result, code) in [("ok", 0), ("error", 1)] {
                let (exited, rest, took) = end_of_child(result, Some(signal));
                assert_eq!(exited, Some(code), "signal {signal}, {result}: {rest}");
                assert!(took < LEFTOVERS / 2, "{took:?}");
            }
        }
    }

    /// The units, the chart and the docs name the same limit, and a stop that is stuck
    /// at every step ends by itself before it.
    #[test]
    fn every_supervisor_gives_the_node_the_same_time() {
        let own = LOOP_BREAK + PEERS + FLUSH + SAVE + LEFTOVERS;
        assert!(own <= SUPERVISOR_LIMIT, "{own:?}");
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        const TROUBLESHOOTING: &str = "docs/src/reference/troubleshooting.md";
        for (file, key) in [
            ("deploy/dugite-node.service", "\nTimeoutStopSec="),
            ("deploy/dugite-bp.service", "\nTimeoutStopSec="),
            (
                "charts/dugite-node/values.yaml",
                "\nterminationGracePeriodSeconds: ",
            ),
            (
                "docs/src/running/kubernetes.md",
                "\nterminationGracePeriodSeconds: ",
            ),
            ("docs/src/installation.md", "--stop-timeout "),
            (TROUBLESHOOTING, "TimeoutStopSec="),
            (TROUBLESHOOTING, "terminationGracePeriodSeconds: "),
            (TROUBLESHOOTING, "--stop-timeout "),
            (TROUBLESHOOTING, "docker stop --time "),
            (TROUBLESHOOTING, "stop_grace_period: "),
        ] {
            let text = std::fs::read_to_string(repo.join(file)).expect(file);
            let named: Vec<u64> = text
                .split(key)
                .skip(1)
                .map(|rest| {
                    let digits = rest.find(|c: char| !c.is_ascii_digit());
                    rest[..digits.unwrap_or(rest.len())].parse().expect(file)
                })
                .collect();
            assert!(!named.is_empty(), "{file} names no {key}");
            let limit = SUPERVISOR_LIMIT.as_secs();
            assert!(named.iter().all(|n| *n == limit), "{file}: {key}{named:?}");
        }
    }
}
