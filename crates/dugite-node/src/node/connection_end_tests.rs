//! What the log says about the end of a peer connection: `supervise_mux` in
//! `peer_connection.rs`.

use std::net::SocketAddr;
use std::time::Duration;

use dugite_network::accept::CAUSED_BY_STRANGERS;
use dugite_network::mux::channel::MuxChannel;
use dugite_network::mux::segment::Direction;
use dugite_network::mux::{Mux, MuxEnd};
use dugite_network::protocol::{PROTOCOL_N2N_KEEPALIVE, SMALL_BYTE_LIMIT};
use dugite_network::{MuxError, TcpBearer};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::forge_clock_tests::{capture_logs, one_log_test_at_a_time, Capture};
use super::peer_connection::supervise_mux_for_test;

/// A connection, for its lines in the log.
#[derive(Clone, Copy)]
struct Connection {
    addr: SocketAddr,
    /// How many lines the log had with `addr` before: the system can give the port of a
    /// connection that has ended to a later one of the same test. Linux does.
    earlier: usize,
}

impl Connection {
    fn lines(self, log: &Capture) -> Vec<String> {
        log.lines_with(&format!("addr={}", self.addr))
            .split_off(self.earlier)
    }
}

/// A mux under `supervise_mux`, and the peer's end of its connection.
struct Supervised {
    peer: tokio::net::TcpStream,
    connection: Connection,
    channel: MuxChannel,
    close: CancellationToken,
    cancel: CancellationToken,
    end: MuxEnd,
    task: JoinHandle<Result<(), MuxError>>,
}

/// `initiator`: whether we opened the connection. `dialled`: whether our governor has it.
async fn supervised(
    log: &Capture,
    initiator: bool,
    dialled: bool,
    prepare: impl FnOnce(&tokio::net::TcpStream),
) -> Supervised {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let (peer, accepted) = tokio::join!(tokio::net::TcpStream::connect(at), listener.accept());
    let (stream, addr) = accepted.unwrap();
    prepare(&stream);
    let earlier = log.lines_with(&format!("addr={addr}")).len();
    let mut mux = Mux::new(TcpBearer::new(stream).unwrap(), initiator);
    let channel = mux.subscribe(
        PROTOCOL_N2N_KEEPALIVE,
        Direction::InitiatorDir,
        SMALL_BYTE_LIMIT,
    );
    let (close, end) = (mux.close_token(), mux.end());
    let cancel = CancellationToken::new();
    let task = supervise_mux_for_test(addr, mux, cancel.child_token(), dialled);
    Supervised {
        peer: peer.unwrap(),
        connection: Connection { addr, earlier },
        channel,
        close,
        cancel,
        end,
        task,
    }
}

/// The one line about the end of a connection, once `task` has ended.
async fn line_on_the_end(
    log: &Capture,
    connection: Connection,
    task: JoinHandle<Result<(), MuxError>>,
) -> String {
    let ended = tokio::time::timeout(Duration::from_secs(20), task).await;
    let _ = ended.expect("the mux ends").expect("the mux task");
    let mut lines = connection.lines(log);
    assert_eq!(lines.len(), 1, "{lines:?}");
    lines.remove(0)
}

fn assert_says(line: &str, how: &str) {
    assert!(line.contains("INFO"), "{line}");
    assert!(
        line.contains("connection ended, not by this node"),
        "{line}"
    );
    assert!(line.contains(&format!("how={how} lived_secs=")), "{line}");
}

/// Between two SDUs and within one.
#[tokio::test]
async fn the_log_names_the_end_of_the_peers_stream() {
    let _one = one_log_test_at_a_time().await;
    let (log, _guard) = capture_logs();
    for sent in [0, 1] {
        let mut c = supervised(&log, true, true, |_| {}).await;
        c.peer.write_all(&vec![0; sent]).await.unwrap();
        drop(c.peer);
        assert_says(
            &line_on_the_end(&log, c.connection, c.task).await,
            "end of stream",
        );
    }
}

#[tokio::test]
async fn the_log_names_a_reset_by_the_peer() {
    let _one = one_log_test_at_a_time().await;
    let (log, _guard) = capture_logs();
    let c = supervised(&log, true, true, |_| {}).await;
    socket2::SockRef::from(&c.peer)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(c.peer);
    assert_says(&line_on_the_end(&log, c.connection, c.task).await, "reset");
}

/// The peer stays, so that no read ends the connection.
#[tokio::test]
async fn the_log_names_a_failed_write() {
    let _one = one_log_test_at_a_time().await;
    let (log, _guard) = capture_logs();
    let c = supervised(&log, true, true, |ours| {
        socket2::SockRef::from(ours)
            .shutdown(std::net::Shutdown::Write)
            .unwrap();
    })
    .await;
    c.channel.send(vec![0x81, 0x02]).await.unwrap();
    assert_says(
        &line_on_the_end(&log, c.connection, c.task).await,
        "failed write",
    );
    drop(c.peer);
}

#[tokio::test(start_paused = true)]
async fn the_log_says_how_long_a_connection_lived() {
    let _one = one_log_test_at_a_time().await;
    let (log, _guard) = capture_logs();
    let c = supervised(&log, true, true, |_| {}).await;
    tokio::time::sleep(Duration::from_secs(90)).await;
    drop(c.peer);
    // No timer here: the paused clock would run ahead of the socket.
    c.task.await.unwrap().unwrap();
    let lines = c.connection.lines(&log);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("lived_secs=90"), "{lines:?}");
}

/// The peer has ended its stream, and waits for our answer. The time in which the mux
/// still writes one does not pass before we close the connection: the clock is paused.
#[tokio::test(start_paused = true)]
async fn the_log_says_nothing_of_a_connection_that_we_close() {
    let _one = one_log_test_at_a_time().await;
    let (log, _guard) = capture_logs();
    for after_the_reply in [true, false] {
        let c = supervised(&log, false, true, |_| {}).await;
        drop(c.peer);
        while c.end.of_bearer().is_none() {
            tokio::task::yield_now().await;
        }
        if after_the_reply {
            c.close.cancel();
        } else {
            c.cancel.cancel();
        }
        c.task.await.unwrap().unwrap();
        let lines = c.connection.lines(&log);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("DEBUG"),
            "after a reply: {after_the_reply}: {lines:?}"
        );
    }
}

/// Strangers decide how often they come and go: one line a minute is Info, the others
/// are Debug.
#[tokio::test]
async fn strangers_cannot_fill_the_log_with_the_ends_of_their_connections() {
    let _one = one_log_test_at_a_time().await;
    let (log, _guard) = capture_logs();
    for (dialled, info) in [(true, 3..=3), (false, 0..=1)] {
        let mut written = 0;
        for _ in 0..3 {
            let c = supervised(&log, true, dialled, |_| {}).await;
            drop(c.peer);
            let line = line_on_the_end(&log, c.connection, c.task).await;
            assert!(line.contains("how=end of stream"), "{line}");
            written += usize::from(line.contains("INFO"));
        }
        // None, if another test of this process has caused one in the last minute.
        assert!(
            info.contains(&written),
            "dialled: {dialled}: {written} at Info"
        );
    }
}

/// The counter is a sign of misbehaviour, and strangers come and go all day.
#[tokio::test]
async fn only_an_end_within_an_sdu_counts_as_caused_by_a_stranger() {
    // Tests that run beside this one in the same process can add a few.
    const ENDS: u64 = 50;
    let _one = one_log_test_at_a_time().await;
    let (log, _guard) = capture_logs();
    for sent in [0, 1] {
        let before = CAUSED_BY_STRANGERS.load(std::sync::atomic::Ordering::Relaxed);
        for _ in 0..ENDS {
            let mut c = supervised(&log, true, false, |_| {}).await;
            c.peer.write_all(&vec![0; sent]).await.unwrap();
            drop(c.peer);
            line_on_the_end(&log, c.connection, c.task).await;
        }
        let counted = CAUSED_BY_STRANGERS.load(std::sync::atomic::Ordering::Relaxed) - before;
        assert_eq!(
            counted >= ENDS,
            sent > 0,
            "{sent} bytes of an SDU: {counted} counted"
        );
    }
}
