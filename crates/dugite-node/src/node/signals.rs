//! A signal to the running node is not lost.
//!
//! tokio's signal handler writes to a socket and ignores it if that fails; a worker
//! thread then has to read it and wake the listener. A [`Listener`] counts the signal
//! in the handler as well and looks at the count every second. Only the count says
//! that there was a signal; tokio only says when to look, so that a signal seen both
//! ways acts once. As with tokio, several signals before one is received are one.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use tokio::signal::unix::{signal, Signal, SignalKind};

/// How late a signal is received that tokio does not deliver.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// The signals up to 31, which are all that are not real-time signals.
const SIGNALS: usize = 32;

/// How many of each signal have arrived.
static ARRIVED: [AtomicUsize; SIGNALS] = [const { AtomicUsize::new(0) }; SIGNALS];

/// Count `kind` from now on. The handler stays for the life of the process.
fn count(kind: SignalKind) -> io::Result<&'static AtomicUsize> {
    static COUNTED: [OnceLock<Result<(), Option<i32>>>; SIGNALS] =
        [const { OnceLock::new() }; SIGNALS];
    let number = kind.as_raw_value();
    let index = usize::try_from(number)
        .ok()
        .filter(|index| *index < SIGNALS)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let arrived = &ARRIVED[index];
    COUNTED[index]
        .get_or_init(|| {
            // SAFETY: the action only adds to an atomic, which is async-signal-safe.
            let registered = unsafe {
                signal_hook_registry::register(number, move || {
                    arrived.fetch_add(1, Ordering::SeqCst);
                })
            };
            registered.map(drop).map_err(|e| e.raw_os_error())
        })
        .map_err(|code| match code {
            Some(code) => io::Error::from_raw_os_error(code),
            None => io::Error::other("registering the signal handler failed"),
        })?;
    Ok(arrived)
}

/// In place of tokio's [`Signal`].
pub(crate) struct Listener {
    /// `None` in a test: tokio delivers nothing.
    tokio: Option<Signal>,
    arrived: &'static AtomicUsize,
    /// The count when a signal was last received.
    received: usize,
}

impl Listener {
    /// Every signal from the return of this function on is received.
    pub(crate) fn new(kind: SignalKind) -> io::Result<Self> {
        // Counted before tokio's handler wakes anybody, if tokio has none yet.
        let arrived = count(kind)?;
        let received = arrived.load(Ordering::SeqCst);
        Ok(Self {
            tokio: Some(signal(kind)?),
            arrived,
            received,
        })
    }

    /// Wait for a signal. Cancel safe: one that arrives meanwhile is received by
    /// the next call.
    pub(crate) async fn recv(&mut self) {
        loop {
            let arrived = self.arrived.load(Ordering::SeqCst);
            if arrived != self.received {
                self.received = arrived;
                return;
            }
            let delivered = async {
                match &mut self.tokio {
                    Some(signal) => signal.recv().await,
                    None => std::future::pending().await,
                }
            };
            // Either way: look at the count.
            let _ = tokio::time::timeout(LOOK_EVERY, delivered).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    // Each test has a signal of its own: a signal reaches the whole process.

    fn raise(kind: SignalKind) {
        // SAFETY: `raise` has no memory effects, and the signal has a handler. It
        // has run when `raise` returns.
        assert_eq!(unsafe { libc::raise(kind.as_raw_value()) }, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_signal_that_tokio_does_not_deliver_is_received_once() {
        let kind = SignalKind::user_defined1();
        let mut listener = Listener::new(kind).unwrap();
        listener.tokio = None;
        let next = tokio::spawn(async move {
            listener.recv().await;
            listener
        });
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!next.is_finished(), "control: no signal yet");
        raise(kind);
        let mut listener = timeout(Duration::from_secs(2), next)
            .await
            .expect("the count is looked at every second")
            .unwrap();
        let again = timeout(Duration::from_secs(5), listener.recv()).await;
        again.expect_err("one signal, received twice");
    }

    #[tokio::test]
    async fn a_signal_that_is_seen_both_ways_is_received_once() {
        let kind = SignalKind::user_defined2();
        let mut listener = Listener::new(kind).unwrap();
        for _ in 0..2 {
            raise(kind);
            // By the count, before tokio had a turn to deliver it.
            timeout(Duration::from_secs(10), listener.recv())
                .await
                .expect("the signal is received");
            let again = timeout(Duration::from_millis(2500), listener.recv()).await;
            again.expect_err("one signal, received twice");
        }
    }

    /// The only worker is busy when the signal arrives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_signal_to_a_busy_runtime_is_received_once() {
        let kind = SignalKind::window_change();
        let mut listener = Listener::new(kind).unwrap();
        let (received_tx, received) = std::sync::mpsc::channel();
        tokio::spawn(async move {
            loop {
                listener.recv().await;
                received_tx.send(()).unwrap();
            }
        });
        let (busy_tx, busy) = std::sync::mpsc::channel();
        let (free, until_free) = std::sync::mpsc::channel::<()>();
        tokio::spawn(async move {
            busy_tx.send(()).unwrap();
            let _ = until_free.recv();
        });
        busy.recv().unwrap();
        raise(kind);
        let early = received.recv_timeout(Duration::from_millis(1500));
        early.expect_err("control: the worker is busy");
        free.send(()).unwrap();
        received
            .recv_timeout(Duration::from_secs(20))
            .expect("the signal is received once the worker is free");
        let again = received.recv_timeout(Duration::from_millis(2500));
        again.expect_err("one signal, received twice");
    }
}
