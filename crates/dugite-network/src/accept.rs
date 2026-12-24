//! What a server does when `accept` fails: those for peers, local clients, metrics
//! and gRPC.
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
use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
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
pub struct LogLimit {
    last: Option<Instant>,
    left_out: u64,
}

impl LogLimit {
    /// The number of lines left out since the last one, if this one is due.
    pub fn due(&mut self) -> Option<u64> {
        if self.last.is_some_and(|last| last.elapsed() < LOG_INTERVAL) {
            self.left_out += 1;
            return None;
        }
        self.last = Some(Instant::now());
        Some(std::mem::take(&mut self.left_out))
    }

    #[cfg(test)]
    pub(crate) fn a_minute_passes(&mut self) {
        self.last = self.last.and_then(|last| last.checked_sub(LOG_INTERVAL));
    }
}

/// What strangers have caused that is worth a log line, whether it was written or not.
/// [`crate::log_for_peer!`] counts here.
pub static CAUSED_BY_STRANGERS: AtomicU64 = AtomicU64::new(0);

/// The [`LogLimit`] of one place in the code, for all peers together. For
/// [`crate::log_for_peer!`].
#[doc(hidden)]
pub struct StrangerLimit(parking_lot::Mutex<LogLimit>);

impl StrangerLimit {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self(parking_lot::Mutex::new(LogLimit {
            last: None,
            left_out: 0,
        }))
    }

    pub fn note(&self, counted: bool) -> Option<u64> {
        if counted {
            CAUSED_BY_STRANGERS.fetch_add(1, Ordering::Relaxed);
        }
        self.0.lock().due()
    }
}

/// Log what a peer has caused. A stranger decides how often that is, so of what strangers
/// cause at one place in the code, one line a minute has the level given and the number
/// left out; the others are Debug. What `stranger = false` causes is logged each time: a
/// peer that we have chosen, or that the topology names.
///
/// `counted = false` after `stranger` keeps it out of [`accept::CAUSED_BY_STRANGERS`]: what
/// peers do in the ordinary course is no sign of misbehaviour.
///
/// [`accept::CAUSED_BY_STRANGERS`]: crate::accept::CAUSED_BY_STRANGERS
#[macro_export]
macro_rules! log_for_peer {
    ($level:ident, stranger = $stranger:expr, counted = $counted:expr, $($line:tt)+) => {{
        static LIMIT: $crate::accept::StrangerLimit = $crate::accept::StrangerLimit::new();
        let left_out = if $stranger { LIMIT.note($counted) } else { Some(0) };
        match left_out {
            Some(0) => ::tracing::event!(::tracing::Level::$level, $($line)+),
            Some(left_out) => {
                ::tracing::event!(::tracing::Level::$level, left_out, $($line)+)
            }
            None => ::tracing::debug!($($line)+),
        }
    }};
    ($level:ident, stranger = $stranger:expr, $($line:tt)+) => {
        $crate::log_for_peer!($level, stranger = $stranger, counted = true, $($line)+)
    };
}

/// The start of a text that a peer has sent, for the log.
pub fn shortened(text: &str) -> &str {
    const LONGEST: usize = 200;
    match text.char_indices().nth(LONGEST) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// What a limit on the connections from one address counts by. With IPv6 it is the /64:
/// a host usually has a whole one, and could take a new address for each connection.
/// Not for the limit on all peers, which counts as cardano-node does.
pub fn limit_key(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) if !v6.is_loopback() => {
            Ipv6Addr::from_bits(v6.to_bits() & (u128::MAX << 64)).into()
        }
        address => address,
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
pub struct AcceptFailures {
    server: &'static str,
    log: LogLimit,
    resume: Option<Instant>,
}

impl AcceptFailures {
    /// `server` names the server in the log.
    pub fn new(server: &'static str) -> Self {
        Self {
            server,
            log: LogLimit::default(),
            resume: None,
        }
    }

    /// Await `accept`, the next call to it, after the pause if the last one failed.
    /// If this is dropped during the pause, the next call waits for the rest.
    pub async fn pause_before<T>(&mut self, accept: impl Future<Output = T>) -> T {
        // Not a sleep of zero: that waits for the next tick of the timer, 1 ms.
        if let Some(resume) = self.resume {
            tokio::time::sleep_until(resume).await;
            self.resume = None;
        }
        accept.await
    }

    /// Log the error and set the pause it needs, if any.
    pub fn note(&mut self, error: &std::io::Error) {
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

    #[test]
    fn a_text_from_a_peer_is_cut_between_two_characters() {
        assert_eq!(shortened("refused"), "refused");
        assert_eq!(shortened(&"\u{e9}".repeat(200)).chars().count(), 200);
        assert_eq!(shortened(&"\u{e9}".repeat(5760)).chars().count(), 200);
    }

    #[test]
    fn an_ipv6_address_counts_as_its_64_and_any_other_as_itself() {
        let key = |address: &str| limit_key(address.parse().unwrap()).to_string();
        assert_eq!(key("2001:db8:1:2:3:4:5:6"), "2001:db8:1:2::");
        assert_eq!(key("2001:db8:1:2:ffff::"), "2001:db8:1:2::");
        assert_eq!(key("2001:db8:1:3:3:4:5:6"), "2001:db8:1:3::");
        assert_eq!(key("::1"), "::1");
        assert_eq!(key("192.0.2.1"), "192.0.2.1");
        assert_eq!(key("::ffff:192.0.2.1"), "192.0.2.1");
    }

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
}
