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
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

/// When the start is alive.
#[derive(Clone, Copy)]
pub(crate) struct Liveness {
    /// `--liveness-threshold-secs`; 0: always.
    pub(crate) threshold_secs: u64,
    /// The time since the last piece of work; `None`: there was none yet.
    pub(crate) idle: fn() -> Option<Duration>,
}

/// What the server answers: about the start, and once `metrics` is set, about the
/// node.
struct Answers {
    liveness: Liveness,
    started: Instant,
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
            idle,
        } = self.liveness;
        let started = self.started.elapsed();
        let idle = idle().map_or(started, |idle| idle.min(started));
        threshold_secs == 0 || idle.as_secs() <= threshold_secs
    }
}

/// The metrics server of a node that is starting. Dropping it ends the server.
pub(crate) struct StartupProbe {
    answers: Arc<Answers>,
    stop: watch::Sender<bool>,
    /// Resolves when the port is bound, with an error if it could not be.
    bound: oneshot::Receiver<()>,
    server: JoinHandle<()>,
    /// Makes the server panic.
    #[cfg(test)]
    panic_for_test: Arc<tokio::sync::Notify>,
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
            started: Instant::now(),
            metrics: OnceLock::new(),
        });
        let (stop, mut stopped) = watch::channel(false);
        let (is_bound, bound) = oneshot::channel();
        let answering = answers.clone();
        let host = host.to_owned();
        #[cfg(test)]
        let panic_for_test = Arc::new(tokio::sync::Notify::new());
        #[cfg(test)]
        let panics = panic_for_test.clone();
        // Not linked to the node, which does not exist yet: see `hand_over`.
        let server = tokio::spawn(async move {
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
            #[cfg(test)]
            let stopped = async move {
                tokio::select! {
                    () = stopped => {}
                    () = panics.notified() => panic!("test: the metrics server"),
                }
            };
            serve(listener, move |request| answering.respond(request), stopped).await;
        });
        Ok(Self {
            answers,
            stop,
            bound,
            server,
            #[cfg(test)]
            panic_for_test,
        })
    }

    /// From now on answer with the node's metrics, until `shutdown`. Returns the
    /// server, for the node to watch. `None`: the port could not be bound, and
    /// there is no server.
    pub(crate) async fn hand_over(
        self,
        metrics: Arc<NodeMetrics>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Option<JoinHandle<()>> {
        let _ = self.answers.metrics.set(metrics);
        if self.bound.await.is_err() {
            return None;
        }
        let stop = self.stop;
        // Not linked either: without it `stop` is dropped, which ends the server.
        tokio::spawn(async move {
            let _ = shutdown.changed().await;
            let _ = stop.send(true);
        });
        Some(self.server)
    }

    /// What makes the server panic, and what ends it.
    #[cfg(test)]
    pub(crate) fn ends_for_test(&self) -> (Arc<tokio::sync::Notify>, tokio::task::AbortHandle) {
        (self.panic_for_test.clone(), self.server.abort_handle())
    }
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
        idle: || None,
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
        let server = probe.hand_over(Arc::new(NodeMetrics::new()), stopped).await;
        assert!(get(at, "/health").contains("200"));
        assert!(get(at, "/metrics").contains("200"));
        stop.send(true).unwrap();
        while TcpStream::connect(at).is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        server.expect("the server").await.unwrap();
    }

    /// A start that does no work any more is not alive, and is again with the next
    /// piece of work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_that_is_stuck_is_not_alive() {
        static WORK: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        let work = || *WORK.lock().unwrap() = Some(Instant::now());
        let (_probe, at) = probe(Liveness {
            threshold_secs: 1,
            idle: || WORK.lock().unwrap().map(|at| at.elapsed()),
        })
        .await;
        for _ in 0..12 {
            work();
            assert!(get(at, "/live").contains("200"), "work is done");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        assert!(get(at, "/live").contains("503"), "none for two seconds");
        work();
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
        assert!(probe
            .hand_over(Arc::new(NodeMetrics::new()), stopped)
            .await
            .is_some());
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
        assert!(probe
            .hand_over(Arc::new(NodeMetrics::new()), stopped)
            .await
            .is_none());
    }
}
