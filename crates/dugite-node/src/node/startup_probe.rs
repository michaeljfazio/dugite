//! The metrics port while the node is opening its database.
//!
//! `Node::new` can take long: after an unclean stop every stored block is
//! checked, on a slow disk for longer than a liveness probe waits. A supervisor
//! that kills the node then makes the next start begin the check again, without
//! end. So the metrics server starts before the database is opened. Until
//! `Node::run` hands the metrics over, `/live` answers 200 as long as the start
//! gets on with its work (`dugite_storage::progress`), and everything else 503, so
//! that nothing takes the node for ready.
//!
//! It is one server from the start to the stop of the process: the limits on
//! connections, on the time and size of a request and on the pause after a failed
//! accept are those of [`serve`], and they count the connections from
//! before and after the change together.

use crate::metrics::{bind_metrics_listener, route_request, serve, NodeMetrics};
use std::sync::{Arc, OnceLock};
use tokio::sync::{oneshot, watch};

/// When the start is alive.
#[derive(Clone, Copy)]
pub(crate) struct Liveness {
    /// `--liveness-threshold-secs`; 0: always.
    pub(crate) threshold_secs: u64,
    /// Unix milliseconds of the last piece of work; 0: none yet.
    pub(crate) last_progress: fn() -> u64,
}

/// What the server answers: about the start, and once `metrics` is set, about the
/// node.
struct Answers {
    liveness: Liveness,
    started: u64,
    metrics: OnceLock<Arc<NodeMetrics>>,
}

impl Answers {
    fn respond(&self, request: &str) -> String {
        match self.metrics.get() {
            Some(metrics) => route_request(request, metrics),
            None => while_starting(request, self.is_alive()),
        }
    }

    fn is_alive(&self) -> bool {
        let Liveness {
            threshold_secs,
            last_progress,
        } = self.liveness;
        let last = last_progress().max(self.started);
        threshold_secs == 0 || now_ms().saturating_sub(last) / 1000 <= threshold_secs
    }
}

/// The metrics server of a node that is starting. Dropping it ends the server.
pub(crate) struct StartupProbe {
    answers: Arc<Answers>,
    stop: watch::Sender<bool>,
    /// Resolves when the port is bound, with an error if it could not be.
    bound: oneshot::Receiver<()>,
}

impl StartupProbe {
    /// Bind `port` of `host` and answer on it, also while the start blocks the calling
    /// thread. With `require` (`--require-metrics`) a failure to bind is an error;
    /// otherwise `Node::run` tries again.
    pub(crate) async fn start(
        host: &str,
        port: u16,
        require: bool,
        liveness: Liveness,
    ) -> std::io::Result<Self> {
        let listener = if require {
            Some(bind_metrics_listener(host, port).await?)
        } else {
            None
        };
        let answers = Arc::new(Answers {
            liveness,
            started: now_ms(),
            metrics: OnceLock::new(),
        });
        let (stop, mut stopped) = watch::channel(false);
        let (is_bound, bound) = oneshot::channel();
        let server = answers.clone();
        let host = host.to_owned();
        tokio::spawn(async move {
            let listener = match listener {
                Some(listener) => listener,
                None => match bind_metrics_listener(&host, port).await {
                    Ok(listener) => listener,
                    // Logged there; `is_bound` is dropped.
                    Err(_) => return,
                },
            };
            let _ = is_bound.send(());
            let stopped = async move {
                let _ = stopped.changed().await;
            };
            serve(listener, move |request| server.respond(request), stopped).await;
        });
        Ok(Self {
            answers,
            stop,
            bound,
        })
    }

    /// From now on answer with the node's metrics, until `shutdown`. `false`: the
    /// port could not be bound, and there is no server.
    pub(crate) async fn hand_over(
        self,
        metrics: Arc<NodeMetrics>,
        mut shutdown: watch::Receiver<bool>,
    ) -> bool {
        let _ = self.answers.metrics.set(metrics);
        if self.bound.await.is_err() {
            return false;
        }
        let stop = self.stop;
        tokio::spawn(async move {
            let _ = shutdown.changed().await;
            let _ = stop.send(true);
        });
        true
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn while_starting(request: &str, alive: bool) -> String {
    const REFUSED: &str = "503 Service Unavailable";
    let (status, body) = match (request.starts_with("GET /live"), alive) {
        (true, true) => ("200 OK", r#"{"alive":true,"status":"starting"}"#),
        (true, false) => (REFUSED, r#"{"alive":false,"status":"starting"}"#),
        (false, _) => (REFUSED, r#"{"ready":false,"status":"starting"}"#),
    };
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{ErrorKind, Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(60);

    /// The status line that `GET path` gets, from a blocking client.
    fn get(at: SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(at).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\n\r\n").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer.lines().next().unwrap_or_default().to_owned()
    }

    /// Whether the server closes the connection by the end of `wait`.
    fn is_closed(connection: &mut TcpStream, wait: Duration) -> bool {
        connection.set_read_timeout(Some(wait)).unwrap();
        match connection.read(&mut [0; 1]) {
            Ok(n) => n == 0,
            Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        }
    }

    const WAITS_LONG: Liveness = Liveness {
        threshold_secs: 600,
        last_progress: || 0,
    };

    async fn probe(liveness: Liveness) -> (StartupProbe, SocketAddr) {
        // A port that was free a moment ago.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let probe = StartupProbe::start("127.0.0.1", port, true, liveness)
            .await
            .unwrap();
        (probe, SocketAddr::from(([127, 0, 0, 1], port)))
    }

    /// While the calling thread is blocked, as `Node::new` blocks it, the node is
    /// alive and not ready; then the same server answers with the node's metrics,
    /// and ends with the node.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_blocked_start_is_alive_and_not_ready() {
        let (probe, at) = probe(WAITS_LONG).await;
        assert!(get(at, "/live").contains("200"));
        for path in ["/health", "/ready", "/metrics", "/ekg", "/"] {
            assert!(get(at, path).contains("503"), "{path}");
        }
        let (stop, stopped) = watch::channel(false);
        assert!(probe.hand_over(Arc::new(NodeMetrics::new()), stopped).await);
        assert!(get(at, "/health").contains("200"));
        assert!(get(at, "/metrics").contains("200"));
        stop.send(true).unwrap();
        while TcpStream::connect(at).is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A start that does no work any more is not alive, and is again with the next
    /// piece of work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_that_is_stuck_is_not_alive() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static WORK: AtomicU64 = AtomicU64::new(0);
        let (_probe, at) = probe(Liveness {
            threshold_secs: 1,
            last_progress: || WORK.load(Ordering::Relaxed),
        })
        .await;
        for _ in 0..12 {
            WORK.store(now_ms(), Ordering::Relaxed);
            assert!(get(at, "/live").contains("200"), "work is done");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        assert!(get(at, "/live").contains("503"), "none for two seconds");
        WORK.store(now_ms(), Ordering::Relaxed);
        assert!(get(at, "/live").contains("200"));
    }

    /// The limits of the metrics server hold during the start: one host has five
    /// connections, the oldest makes room, and one that sends nothing is closed
    /// after five seconds. Those from the start still count after the change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_limits_hold_during_the_start_and_over_the_change() {
        let (probe, at) = probe(WAITS_LONG).await;
        let connect = || TcpStream::connect(at).unwrap();
        let soon = Duration::from_secs(3);
        let still = Duration::from_millis(1);

        let mut idle: Vec<_> = (0..5).map(|_| connect()).collect();
        // A probe from the same address is answered, in the place of the oldest.
        assert!(get(at, "/live").contains("200"));
        assert!(is_closed(&mut idle[0], soon));
        idle.push(connect());
        assert!(!is_closed(&mut idle[1], still));

        let (_stop, stopped) = watch::channel(false);
        assert!(probe.hand_over(Arc::new(NodeMetrics::new()), stopped).await);
        idle.push(connect());
        assert!(is_closed(&mut idle[1], soon), "counted with the new one");
        assert!(!is_closed(&mut idle[6], still));
        for silent in &mut idle[2..] {
            assert!(is_closed(silent, Duration::from_secs(20)));
        }
    }

    /// `--require-metrics`: a taken port fails the start before the database is
    /// opened; without it the start goes on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_taken_port_is_fatal_only_when_metrics_are_required() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        assert!(StartupProbe::start("127.0.0.1", port, true, WAITS_LONG)
            .await
            .is_err());
        let probe = StartupProbe::start("127.0.0.1", port, false, WAITS_LONG)
            .await
            .unwrap();
        let (_stop, stopped) = watch::channel(false);
        assert!(!probe.hand_over(Arc::new(NodeMetrics::new()), stopped).await);
    }
}
