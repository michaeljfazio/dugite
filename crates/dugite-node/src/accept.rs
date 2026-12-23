//! What a server does when `accept` fails.
//!
//! cardano-node runs one loop for its peers and its local clients
//! (ouroboros-network 2.1.1.0 `Ouroboros/Network/Server.hs` L215-231). After
//! `ECONNABORTED` it waits half a second and goes on. Any other error, such as no
//! free file descriptor, is thrown and ends the process. dugite differs in both:
//!
//! - It goes on at once after an error of one connection. A remote party can cause
//!   one, and with a wait it could hold up the others.
//! - It waits and tries again after any other error, for a remote party must not be
//!   able to stop the node by using up its file descriptors.

use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, error};

/// The pause after `accept` failed for a reason that lasts, such as no free file
/// descriptor. On Linux the connection still waits, so without a pause the next
/// call fails at once. macOS closes the connection, and each further call would
/// lose another one.
const ACCEPT_PAUSE: Duration = Duration::from_secs(1);
/// The time between two log lines on the same matter: a remote party decides how
/// often it happens.
const LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Lets a log line through once per [`LOG_INTERVAL`] and counts the others.
#[derive(Default)]
pub(crate) struct LogLimit {
    last: Option<Instant>,
    left_out: u64,
}

impl LogLimit {
    /// The number of lines left out since the last one, if this one is due.
    pub(crate) fn due(&mut self) -> Option<u64> {
        if self.last.is_some_and(|last| last.elapsed() < LOG_INTERVAL) {
            self.left_out += 1;
            return None;
        }
        self.last = Some(Instant::now());
        Some(std::mem::take(&mut self.left_out))
    }
}

/// Whether `accept` failed because of the one connection it was to return. The
/// next call then returns the next connection. A remote party can cause such an
/// error at will, so one that is missing here lets it hold up all others.
fn is_of_one_connection(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{
        ConnectionAborted, ConnectionRefused, ConnectionReset, Interrupted, InvalidInput,
    };
    match error.raw_os_error() {
        // macOS: if the remote party has reset the connection, `accept` can succeed
        // without an address. mio makes this error of it. EINVAL has the same kind,
        // but a code: the socket does not listen, and that lasts.
        None if error.kind() == InvalidInput => true,
        // accept(2) on Linux passes on the network errors that wait on the new
        // connection, and says to treat them like EAGAIN.
        #[cfg(target_os = "linux")]
        Some(
            libc::ENETDOWN
            | libc::EPROTO
            | libc::ENOPROTOOPT
            | libc::EHOSTDOWN
            | libc::ENONET
            | libc::EHOSTUNREACH
            | libc::EOPNOTSUPP
            | libc::ENETUNREACH,
        ) => true,
        _ => matches!(
            error.kind(),
            ConnectionAborted | ConnectionRefused | ConnectionReset | Interrupted
        ),
    }
}

/// The failures of one accept loop.
pub(crate) struct AcceptFailures {
    server: &'static str,
    log: LogLimit,
    resume: Option<Instant>,
}

impl AcceptFailures {
    /// `server` names the server in the log.
    pub(crate) fn new(server: &'static str) -> Self {
        Self {
            server,
            log: LogLimit::default(),
            resume: None,
        }
    }

    /// Await `accept`, the next call to it, after the pause if the last one failed.
    /// If this is dropped during the pause, the next call waits for the rest.
    pub(crate) async fn pause_before<T>(&mut self, accept: impl Future<Output = T>) -> T {
        // Not a sleep of zero: that waits for the next tick of the timer, 1 ms.
        if let Some(resume) = self.resume {
            tokio::time::sleep_until(resume).await;
            self.resume = None;
        }
        accept.await
    }

    /// Log the error and set the pause it needs, if any.
    pub(crate) fn note(&mut self, error: &std::io::Error) {
        let server = self.server;
        if is_of_one_connection(error) {
            debug!(server, "A connection ended before it was accepted: {error}");
            return;
        }
        if let Some(left_out) = self.log.due() {
            error!(
                server,
                left_out, "Cannot accept connections, trying again every second: {error}"
            );
        }
        self.resume = Some(Instant::now() + ACCEPT_PAUSE);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::child_test;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;

    #[test]
    fn only_an_error_of_one_connection_is_passed_over_without_a_pause() {
        let is = |code| is_of_one_connection(&std::io::Error::from_raw_os_error(code));
        assert!(is(libc::ECONNABORTED) && is(libc::ECONNRESET) && is(libc::EINTR));
        for code in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::EINVAL,
            // No error has this code.
            9999,
        ] {
            assert!(!is(code), "{code}");
        }
        #[cfg(target_os = "linux")]
        for code in [
            libc::ENETDOWN,
            libc::EPROTO,
            libc::ENOPROTOOPT,
            libc::EHOSTDOWN,
            libc::ENONET,
            libc::EHOSTUNREACH,
            libc::EOPNOTSUPP,
            libc::ENETUNREACH,
        ] {
            assert!(is(code), "{code}");
        }
        let without_code = |kind: std::io::ErrorKind| is_of_one_connection(&kind.into());
        assert!(without_code(std::io::ErrorKind::InvalidInput));
        assert!(!without_code(std::io::ErrorKind::Other));
    }

    /// A client that resets its connection before it is accepted must not hold up
    /// the next one.
    #[tokio::test]
    async fn a_connection_reset_before_accept_does_not_delay_the_next_one() {
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let listener = match tokio::net::TcpListener::bind(address).await {
                Ok(listener) => listener,
                // A Linux host can be without IPv6.
                Err(e) if cfg!(target_os = "linux") && address.starts_with('[') => {
                    eprintln!("not tested with {address}: {e}");
                    continue;
                }
                Err(e) => panic!("{address}: {e}"),
            };
            let server = listener.local_addr().unwrap();
            for _ in 0..5 {
                let client = std::net::TcpStream::connect(server).unwrap();
                let socket = socket2::SockRef::from(&client);
                socket.set_linger(Some(Duration::ZERO)).unwrap();
            }
            // The resets have to arrive before `accept`.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let client = std::net::TcpStream::connect(server).unwrap();
            let client = client.local_addr().unwrap();

            let (start, mut failed) = (Instant::now(), 0);
            let mut failures = AcceptFailures::new("test");
            loop {
                match failures.pause_before(listener.accept()).await {
                    Ok((_, peer)) if peer == client => break,
                    Ok(_) => {}
                    Err(e) => {
                        failed += 1;
                        failures.note(&e);
                    }
                }
            }
            let waited = start.elapsed();
            assert!(waited < ACCEPT_PAUSE / 2, "{address}: {waited:?}");
            // Without a failure this shows nothing. Only macOS with IPv6 has them.
            if cfg!(target_os = "macos") && address.starts_with('[') {
                assert!(failed > 0, "{address}: no `accept` failed");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_repeated_log_line_is_left_out_for_a_minute() {
        let mut limit = LogLimit::default();
        assert_eq!(limit.due(), Some(0));
        assert_eq!(limit.due(), None);
        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(limit.due(), None);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(limit.due(), Some(2));
        assert_eq!(limit.due(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_failure_pauses_the_next_accept_and_only_that() {
        let error = std::io::Error::from_raw_os_error;
        let mut failures = AcceptFailures::new("test");
        let start = Instant::now();
        failures.pause_before(async {}).await;
        failures.note(&error(libc::ECONNABORTED));
        failures.pause_before(async {}).await;
        assert_eq!(start.elapsed(), Duration::ZERO);

        failures.note(&error(libc::EMFILE));
        // Another branch of the loop's `select!` drops it on the way.
        let part = Duration::from_millis(400);
        let dropped = tokio::time::timeout(part, failures.pause_before(async {})).await;
        assert!(dropped.is_err());
        failures.pause_before(async {}).await;
        // The timer has a resolution of 1 ms.
        let waited = start.elapsed();
        assert!(waited >= ACCEPT_PAUSE, "{waited:?}");
        assert!(
            waited < ACCEPT_PAUSE + Duration::from_millis(10),
            "{waited:?}"
        );
        let resumed = Instant::now();
        failures.pause_before(async {}).await;
        assert_eq!(resumed.elapsed(), Duration::ZERO);
    }

    /// Accept as the loops for peers and local clients do, and count.
    macro_rules! accept_and_count {
        ($listener:expr, $accepted:expr) => {{
            let (listener, accepted) = ($listener, $accepted.clone());
            tokio::spawn(async move {
                let mut failures = AcceptFailures::new("test");
                loop {
                    match failures.pause_before(listener.accept()).await {
                        Ok(_) => _ = accepted.fetch_add(1, SeqCst),
                        Err(e) => failures.note(&e),
                    }
                }
            })
        }};
    }

    /// Peers come over TCP and local clients over a Unix socket. While no file
    /// descriptor is free, waiting connections cost no CPU time, and on Linux none
    /// is lost.
    #[test]
    fn without_file_descriptors_both_kinds_of_listener_wait_and_then_go_on() {
        let Some(dir) = child_test::child_dir() else {
            let dir = tempfile::tempdir().unwrap();
            return child_test::finish(child_test::start(
                "accept::tests::without_file_descriptors_both_kinds_of_listener_wait_and_then_go_on",
                dir.path(),
            ));
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let unix = std::os::unix::net::UnixListener::bind(dir.join("socket")).unwrap();
        tcp.set_nonblocking(true).unwrap();
        unix.set_nonblocking(true).unwrap();
        let peers = socket2::SockAddr::from(tcp.local_addr().unwrap());
        let local = socket2::SockAddr::unix(dir.join("socket")).unwrap();
        let accepted = [(); 2].map(|()| Arc::new(AtomicUsize::new(0)));
        accept_and_count!(tokio::net::TcpListener::from_std(tcp).unwrap(), accepted[0]);
        accept_and_count!(
            tokio::net::UnixListener::from_std(unix).unwrap(),
            accepted[1]
        );
        let kinds = [
            (socket2::Domain::IPV4, &peers),
            (socket2::Domain::UNIX, &local),
        ];
        let clients = kinds.map(|(domain, address)| {
            [(); 5].map(|()| {
                let socket = socket2::Socket::new(domain, socket2::Type::STREAM, None);
                (socket.unwrap(), address)
            })
        });

        let limit = child_test::use_up_descriptors();
        for (client, address) in clients.iter().flatten() {
            client.connect(address).unwrap();
        }
        let before = child_test::cpu_time();
        std::thread::sleep(Duration::from_secs(2));
        let used = child_test::cpu_time() - before;
        let early = [accepted[0].load(SeqCst), accepted[1].load(SeqCst)];
        child_test::set_limit(limit.0, limit.1);
        assert_eq!(early, [0, 0], "accepted without a file descriptor");
        assert!(
            used < Duration::from_millis(300),
            "the listeners used {used:?} of CPU time in 2 s"
        );

        // macOS closes one for each failed `accept`: one a second.
        let lost = if cfg!(target_os = "macos") { 4 } else { 0 };
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        for accepted in accepted {
            while accepted.load(SeqCst) < 5 - lost {
                let count = accepted.load(SeqCst);
                assert!(std::time::Instant::now() < deadline, "{count} of 5");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Read from the source: no test makes the loops inside of `Node::run` fail.
    #[test]
    fn the_loops_of_the_node_pause_after_a_failure() {
        let source = include_str!("node/mod.rs");
        let count = |text: &str| source.matches(text).count();
        assert_eq!(count("listener.accept() =>"), 0, "a loop without the pause");
        assert_eq!(count("tcp_listener.accept()"), 0, "one without the pause");
        assert_eq!(
            count("accept_failures.pause_before(accept_n2n(&tcp_listener))"),
            1
        );
        assert_eq!(count("accept_failures.pause_before(listener.accept())"), 1);
        assert_eq!(count("accept_failures.note(&e)"), 2);
    }
}
