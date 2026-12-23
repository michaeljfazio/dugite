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

    /// The units, the chart and the docs name the same limit, and a stop that is stuck
    /// at every step ends by itself before it.
    #[test]
    fn every_supervisor_gives_the_node_the_same_time() {
        let own = LOOP_BREAK + PEERS + FLUSH + SAVE;
        assert!(own + Duration::from_secs(30) <= SUPERVISOR_LIMIT, "{own:?}");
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
