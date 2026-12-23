//! `dugite_network::accept` without a free file descriptor, and its use in the node.

use crate::child_test;
use dugite_network::accept::AcceptFailures;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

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
            "accept_tests::without_file_descriptors_both_kinds_of_listener_wait_and_then_go_on",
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
