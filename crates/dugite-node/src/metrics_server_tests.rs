//! What a remote party can take from the node through the metrics port.

use super::*;
use crate::child_test;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Instant;

const REQUEST: &[u8] = b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n";
const PROBE: &[u8] = b"GET /live HTTP/1.1\r\nHost: localhost\r\n\r\n";
const WAIT: Duration = Duration::from_secs(60);

/// The metrics server on a free port of this process.
struct Server {
    port: u16,
    connections: Arc<Connections>,
    _stop: tokio::sync::oneshot::Sender<()>,
    _runtime: tokio::runtime::Runtime,
}

fn serve() -> Server {
    serve_as(|peer| peer.ip())
}

/// Every five connections count as from another address.
fn serve_as_if_from_several_addresses() -> Server {
    let mut count = 0;
    serve_as(move |_| {
        count += 1;
        IpAddr::from([10, 0, 0, ((count - 1) / 5) as u8])
    })
}

fn serve_as(address_of: impl FnMut(SocketAddr) -> IpAddr + Send + 'static) -> Server {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(bind_metrics_listener("127.0.0.1", 0))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let metrics = Arc::new(NodeMetrics::new());
    // So that a response to `/metrics` does not fit into the buffers of a client
    // that does not read. On loopback macOS makes them more than 500 KiB,
    // whatever size is set.
    metrics.set_utxo_backend(&"0".repeat(4 << 20));
    let socket = socket2::SockRef::from(&listener);
    socket.set_send_buffer_size(4096).unwrap();
    let connections = Arc::new(Connections::default());
    let open = connections.clone();
    let respond = move |request: &str| route_request(request, &metrics);
    let stopped = async {
        let _ = stopped.await;
    };
    runtime.spawn(accept_loop(listener, respond, stopped, open, address_of));
    Server {
        port,
        connections,
        _stop: stop,
        _runtime: runtime,
    }
}

fn address(port: u16) -> SocketAddr {
    ([127, 0, 0, 1], port).into()
}

/// Whether the server has closed the connection by the end of `wait`.
fn is_closed(connection: &mut TcpStream, wait: Duration) -> bool {
    connection.set_read_timeout(Some(wait)).unwrap();
    match connection.read(&mut [0; 1]) {
        Ok(n) => n == 0,
        Err(e) => !matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
    }
}

/// Whether a client that has sent nothing yet gets a response. Not to `/metrics`:
/// with the small send buffer that one takes more than a second on Linux, and
/// clients served in turn would reach the end of the time for their request.
fn is_served(mut client: impl Read + Write) -> bool {
    let mut response = String::new();
    client.write_all(PROBE).is_ok()
        && client.read_to_string(&mut response).is_ok()
        && response.starts_with("HTTP/1.1 200 OK")
}

/// A client that waits [`WAIT`] at most.
fn connect(port: u16) -> TcpStream {
    let connection = TcpStream::connect(address(port)).unwrap();
    connection.set_read_timeout(Some(WAIT)).unwrap();
    connection
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "not in time: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// One host opens connections and sends nothing.
#[test]
fn one_host_holds_a_few_connections_and_the_oldest_makes_room() {
    let server = serve();
    let mut connections: Vec<TcpStream> = (0..40)
        .map(|_| TcpStream::connect(address(server.port)).unwrap())
        .collect();
    for old in &mut connections[..35] {
        // Sooner than at the end of the time for the request.
        assert!(is_closed(old, Duration::from_secs(3)));
    }
    // The last of them is closed just before the new one takes its place.
    wait_for("the newest five are open", || {
        server.connections.0.lock().len() == 5
    });
    for new in &mut connections[35..] {
        assert!(!is_closed(new, Duration::from_millis(1)));
    }
    drop(connections);
    wait_for("the places are given back", || {
        server.connections.0.lock().is_empty()
    });
}

/// The chart's liveness and readiness probes give up after 5 seconds
/// (`timeoutSeconds` in its `values.yaml`).
fn assert_probe_is_answered(mut probe: TcpStream) {
    let start = Instant::now();
    probe.set_read_timeout(Some(WAIT)).unwrap();
    probe.write_all(PROBE).unwrap();
    let mut response = String::new();
    probe.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[test]
fn a_probe_is_answered_while_idle_clients_hold_every_place() {
    let server = serve_as_if_from_several_addresses();
    let connect = || TcpStream::connect(address(server.port)).unwrap();
    let mut held: Vec<TcpStream> = (0..16).map(|_| connect()).collect();
    wait_for("every place is held", || {
        server.connections.0.lock().len() == MAX_CONNECTIONS
    });
    let probe = connect();
    assert!(is_closed(&mut held[0], WAIT), "the oldest makes room");
    // More of them come before the probe has sent its request.
    for n in 1..4 {
        held.push(connect());
        assert!(is_closed(&mut held[n], WAIT));
    }
    assert_probe_is_answered(probe);
    assert!(!is_closed(&mut held[4], Duration::from_millis(1)));
}

/// Every request is complete and none of the responses is taken. The probe comes
/// right after, on a connection the oldest of them makes room for.
fn assert_probe_is_answered_among_slow_readers(server: &Server, count: usize) {
    let slow: Vec<socket2::Socket> = (0..count)
        .map(|_| {
            let (domain, kind) = (socket2::Domain::IPV4, socket2::Type::STREAM);
            let client = socket2::Socket::new(domain, kind, None).unwrap();
            client.set_recv_buffer_size(4096).unwrap();
            client.connect(&address(server.port).into()).unwrap();
            (&client).write_all(REQUEST).unwrap();
            client
        })
        .collect();
    let ids = || -> Vec<u64> { server.connections.0.lock().iter().map(|c| c.id).collect() };
    wait_for("every place is held by a slow reader", || {
        let open = server.connections.0.lock();
        // The oldest is certain to go only when none is within its grace.
        let old = |c: &Connection| c.answered && c.since.elapsed() >= GRACE;
        open.len() == count && open.iter().all(old)
    });
    let before = ids();
    assert_probe_is_answered(TcpStream::connect(address(server.port)).unwrap());
    wait_for("the probe's place is given back", || ids() == before[1..]);
    drop(slow);
}

/// As when the kubelet and other clients come from one address, behind a
/// Service with source NAT.
#[test]
fn a_probe_is_answered_while_slow_readers_hold_every_place_of_its_address() {
    assert_probe_is_answered_among_slow_readers(&serve(), MAX_CONNECTIONS_PER_ADDRESS);
}

#[test]
fn a_probe_is_answered_while_slow_readers_hold_every_place() {
    let server = serve_as_if_from_several_addresses();
    assert_probe_is_answered_among_slow_readers(&server, MAX_CONNECTIONS);
}

/// The parent is the remote party, the child the node: with the connections
/// open, the node must still be able to open a file, as it does for every
/// stored block it reads.
#[test]
fn idle_metrics_connections_leave_the_node_file_descriptors() {
    if let Some(dir) = child_test::child_dir() {
        let server = serve();
        child_test::set_limit(64, child_test::limit().1);
        std::fs::write(dir.join("port.tmp"), server.port.to_string()).unwrap();
        std::fs::rename(dir.join("port.tmp"), dir.join("port")).unwrap();
        // These two look at the file without opening it.
        wait_for("the connections", || dir.join("connected").exists());
        for _ in 0..50 {
            std::fs::File::open(dir.join("port")).expect("open a stored file");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::os::unix::fs::symlink("-", dir.join("done")).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut child = child_test::start(
        "metrics::server_tests::idle_metrics_connections_leave_the_node_file_descriptors",
        dir.path(),
    );
    wait_for("the node's port", || {
        dir.path().join("port").exists() || child.try_wait().unwrap().is_some()
    });
    let port = std::fs::read_to_string(dir.path().join("port")).unwrap();
    let address = address(port.parse().unwrap());
    let connections: Vec<_> = (0..100)
        .map(|_| TcpStream::connect_timeout(&address, Duration::from_secs(1)))
        .collect();
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(dir.path().join("connected"), "").unwrap();
    child_test::finish(child);
    drop(connections);
}

/// CPU time this process has used.
fn cpu_time() -> Duration {
    // SAFETY: getrusage(2) fills the zeroed struct it is given.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, &mut usage), 0);
        usage
    };
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    time(usage.ru_utime) + time(usage.ru_stime)
}

/// With no file descriptor left, `accept` fails for as long as a connection
/// waits. On Linux that must cost no CPU time. macOS closes the connection for
/// which it had none, so there the pause keeps the others.
#[test]
fn without_file_descriptors_the_listener_waits_and_then_goes_on() {
    if child_test::child_dir().is_none() {
        let dir = tempfile::tempdir().unwrap();
        return child_test::finish(child_test::start(
            "metrics::server_tests::without_file_descriptors_the_listener_waits_and_then_goes_on",
            dir.path(),
        ));
    }
    let server = serve();
    assert!(is_served(connect(server.port)));
    let clients = [(); 5].map(|()| {
        let (domain, kind) = (socket2::Domain::IPV4, socket2::Type::STREAM);
        socket2::Socket::new(domain, kind, None).unwrap()
    });
    let (soft, hard) = child_test::limit();
    // The lowest free descriptor is the one the next open would get.
    let free = {
        use std::os::fd::AsRawFd;
        let probe = std::fs::File::open("/dev/null").unwrap();
        probe.as_raw_fd() as libc::rlim_t
    };
    child_test::set_limit(free, hard);
    let error = std::fs::File::open("/dev/null").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EMFILE));

    for client in &clients {
        client.connect(&address(server.port).into()).unwrap();
    }
    let before = cpu_time();
    std::thread::sleep(Duration::from_secs(2));
    let used = cpu_time() - before;
    child_test::set_limit(soft, hard);
    assert!(
        used < Duration::from_millis(300),
        "the listener used {used:?} of CPU time in 2 s"
    );

    let served = clients
        .iter()
        .filter(|client| {
            client.set_read_timeout(Some(WAIT)).unwrap();
            is_served(*client)
        })
        .count();
    // macOS closes one for each failed `accept`: one a second.
    let lost = if cfg!(target_os = "macos") { 4 } else { 0 };
    assert!(served >= 5 - lost, "{served} of 5 were served");
    assert!(is_served(connect(server.port)));
}

/// The clock is paused, so it moves only if the loop waits for a timer. With a wait
/// before every `accept`, however short, a flood fills the queue of the listener,
/// and the system drops the connections of others before the limits here count.
#[tokio::test(start_paused = true)]
async fn waiting_connections_are_accepted_without_a_pause() {
    let listener = bind_metrics_listener("127.0.0.1", 0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let clients = [(); 5].map(|()| TcpStream::connect(address(port)).unwrap());
    // Between two ticks of the timer.
    tokio::time::advance(Duration::from_micros(500)).await;
    let start = tokio::time::Instant::now();
    let (accepted, mut times) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(accept_loop(
        listener,
        all_metrics,
        std::future::pending(),
        Arc::default(),
        move |peer| {
            accepted.send(tokio::time::Instant::now()).unwrap();
            peer.ip()
        },
    ));
    for _ in &clients {
        assert_eq!(times.recv().await.unwrap() - start, Duration::ZERO);
    }
    server.abort();
}

fn all_metrics(request: &str) -> String {
    route_request(request, &NodeMetrics::new())
}

/// Run a connection against a client that never sends a byte more than `sent`
/// nor reads one, and return how long it lasted. The clock is the paused one.
async fn time_of_a_connection(sent: &[u8]) -> Duration {
    let (mut client, server) = tokio::io::duplex(64);
    client.write_all(sent).await.unwrap();
    let start = tokio::time::Instant::now();
    handle_metrics_connection(server, all_metrics, || true).await;
    drop(client);
    start.elapsed()
}

#[tokio::test(start_paused = true)]
async fn a_silent_or_slow_client_is_cut_off() {
    let about = |time: Duration, seconds: u64| {
        time >= Duration::from_secs(seconds) && time < Duration::from_millis(seconds * 1000 + 100)
    };
    // Nothing, and a request without its end.
    let time = time_of_a_connection(b"").await;
    assert!(about(time, 5), "{time:?}");
    let time = time_of_a_connection(b"GET /metrics HTTP/1.1\r\n").await;
    assert!(about(time, 5), "{time:?}");
    // It does not take the response.
    let time = time_of_a_connection(b"GET / HTTP/1.1\r\n\r\n").await;
    assert!(about(time, 10), "{time:?}");

    // A byte a second does not extend the time.
    let (mut client, server) = tokio::io::duplex(64);
    let trickle = tokio::spawn(async move {
        while client.write_all(b"G").await.is_ok() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    let start = tokio::time::Instant::now();
    handle_metrics_connection(server, all_metrics, || true).await;
    assert!(about(start.elapsed(), 5), "{:?}", start.elapsed());
    trickle.await.unwrap();
}

/// The response to a request sent in the given parts.
async fn response_to(parts: &[&[u8]]) -> String {
    let (mut client, server) = tokio::io::duplex(1 << 20);
    let metrics = NodeMetrics::new();
    let respond = |request: &str| route_request(request, &metrics);
    let send = async {
        for part in parts {
            // Fails if the server has stopped reading.
            let _ = client.write_all(part).await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        response
    };
    tokio::join!(handle_metrics_connection(server, respond, || true), send).1
}

#[tokio::test(start_paused = true)]
async fn a_request_may_come_in_parts_and_not_be_too_large() {
    let split: [&[u8]; 3] = [b"GET /li", b"ve HTTP/1.1\r\nHost: a\r", b"\n\r\n"];
    let response = response_to(&split).await;
    assert!(response.contains("\"alive\":true"), "{response}");

    let request = |size: usize| {
        let mut request = b"GET /live HTTP/1.1\r\nCookie: ".to_vec();
        request.resize(size - 4, b'a');
        request.extend(b"\r\n\r\n");
        request
    };
    let response = response_to(&[&request(8192)]).await;
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    let response = response_to(&[&request(8193)]).await;
    assert!(response.starts_with("HTTP/1.1 431 "), "{response}");
    // Without an end it is not kept until the time is up.
    let start = tokio::time::Instant::now();
    let response = response_to(&[&vec![b'a'; 100_000]]).await;
    assert!(response.starts_with("HTTP/1.1 431 "), "{response}");
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn the_oldest_that_has_not_sent_its_request_or_else_the_oldest_makes_room() {
    let connections = Connections::default();
    let from = |n: u8| IpAddr::from([10, 0, 0, n]);
    let open = |id: u64, address: u8| {
        connections.0.lock().push(Connection {
            id,
            address: from(address),
            answered: false,
            since: tokio::time::Instant::now(),
            task: None,
        });
    };
    let room = |address: u8| connections.make_room(from(address)).map(|c| c.id);

    // 0 to 4 from address 0, 5 to 9 from address 1, and so on: 15 in all.
    for id in 0..15 {
        assert_eq!(room((id / 5) as u8), None);
        open(id, (id / 5) as u8);
    }
    // An address that has five gives up its own oldest, with places free.
    assert_eq!(room(1), Some(5));
    open(15, 1);
    assert_eq!(room(3), None);
    open(16, 3);
    // All 16 are taken: the oldest of all, then the next that is silent.
    assert_eq!(room(4), Some(0));
    open(17, 4);
    assert!(connections.begin_response(1));
    assert_eq!(room(4), Some(2));
    open(18, 4);
    assert!(!connections.begin_response(2), "it is not on the list");

    // Every one is being answered.
    let ids: Vec<u64> = connections.0.lock().iter().map(|c| c.id).collect();
    assert_eq!(ids.len(), 16);
    for id in ids {
        assert!(connections.begin_response(id));
    }
    assert_eq!(room(5), Some(1), "the oldest of all");
    open(19, 5);
    assert!(connections.begin_response(19));
    assert_eq!(room(1), Some(6), "of its own");
    open(20, 1);
    // One that is silent goes before the others, however old they are.
    assert_eq!(room(5), Some(20));
    open(21, 5);
    assert!(connections.begin_response(21));
    assert_eq!(room(5), Some(3));
}

/// Slow readers must not make a probe the first to go in the moment between its
/// connect and its request.
#[tokio::test(start_paused = true)]
async fn a_new_connection_has_a_moment_to_send_its_request() {
    let connections = Connections::default();
    let from = |n: u8| IpAddr::from([10, 0, 0, n]);
    let open = |id: u64| {
        connections.0.lock().push(Connection {
            id,
            address: from(id as u8),
            answered: false,
            since: tokio::time::Instant::now(),
            task: None,
        });
    };
    let room = || connections.make_room(from(100)).map(|c| c.id);
    for id in 0..15 {
        open(id);
        assert!(connections.begin_response(id));
    }
    tokio::time::advance(GRACE).await;
    open(15);
    assert_eq!(room(), Some(0), "the oldest that is being answered");
    open(16);
    // After that a silent one goes before the others again.
    tokio::time::advance(GRACE).await;
    assert_eq!(room(), Some(15));
    open(17);
    // Its request starts the time again for the response.
    assert!(connections.begin_response(16));
    for expected in 1..15 {
        assert_eq!(room(), Some(expected));
        open(17 + expected);
    }
    assert_eq!(room(), Some(17), "all are new: the oldest silent one");
}

#[test]
fn only_an_error_of_one_connection_is_passed_over_without_a_pause() {
    let is = |code| is_of_one_connection(&std::io::Error::from_raw_os_error(code));
    assert!(is(libc::ECONNABORTED) && is(libc::ECONNRESET) && is(libc::EINTR));
    for code in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
        assert!(!is(code), "{code}");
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

/// On loopback only this host can connect, on the unspecified address every one.
#[tokio::test]
async fn the_server_listens_on_the_given_address_only() {
    let bound = |host: &'static str| async move {
        let listener = bind_metrics_listener(host, 0).await?;
        Ok::<_, std::io::Error>(listener.local_addr()?.ip())
    };
    for (host, expected) in [("127.0.0.1", "127.0.0.1"), ("0.0.0.0", "0.0.0.0")] {
        assert_eq!(bound(host).await.unwrap().to_string(), expected);
    }
    assert!(bound("localhost").await.unwrap().is_loopback());
    // Not every machine has IPv6, but the address must be understood.
    if std::net::TcpListener::bind("[::1]:0").is_ok() {
        assert_eq!(bound("::1").await.unwrap().to_string(), "::1");
    }
    // An address of another host.
    assert!(bound("192.0.2.1").await.is_err());
}

/// The listener comes back when the server is stopped, and serves on: the port is
/// never closed in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_server_gives_its_listener_back() {
    let mut listener = bind_metrics_listener("127.0.0.1", 0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    for body in ["first", "second"] {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(super::serve(listener, move |_| body.to_string(), async {
            let _ = stopped.await;
        }));
        let response = tokio::task::spawn_blocking(move || {
            let mut connection = TcpStream::connect(address(port)).unwrap();
            connection.set_read_timeout(Some(WAIT)).unwrap();
            connection.write_all(REQUEST).unwrap();
            let mut response = String::new();
            connection.read_to_string(&mut response).unwrap();
            response
        });
        assert_eq!(response.await.unwrap(), body);
        stop.send(()).unwrap();
        listener = server.await.unwrap();
    }
}
