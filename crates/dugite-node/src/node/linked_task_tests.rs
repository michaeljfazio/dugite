//! A long-running task that dies stops the node; a connection's task does not.

use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::watch;

use super::empty_topology_tests::with_hang_guard;
use super::handshake_reply_tests::{
    assert_reply, frame, n2c_data, n2n_data, node_without_peers, once_up, proposal, receive, send,
    ACCEPT, HANDSHAKE,
};
use super::linked_task::{joined, LinkedTasks};
use super::startup_probe::{Liveness, StartupProbe};
use super::{halt_node, start_point, Node};

fn tasks() -> (LinkedTasks, watch::Sender<Option<String>>) {
    let halt = watch::channel(None).0;
    (LinkedTasks::new(halt.clone()), halt)
}

fn reason(halt: &watch::Sender<Option<String>>) -> String {
    halt.borrow().clone().expect("the node is halted")
}

#[tokio::test]
async fn a_panic_halts_the_node_and_names_the_task() {
    let (tasks, halt) = tasks();
    let (_stop, running) = watch::channel(false);
    // Not a constant, of which the compiler would make a `&str`.
    let n = std::hint::black_box(1);
    let end = tasks.spawn("a", &running, async move { panic!("cause {n}") });
    end.await.unwrap();
    assert_eq!(reason(&halt), "the task 'a' panicked: cause 1");
}

#[tokio::test]
async fn a_task_that_may_end_halts_the_node_only_when_it_panics() {
    let (tasks, halt) = tasks();
    tasks.spawn_may_end("a", async {}).await.unwrap();
    assert!(halt.borrow().is_none());
    let end = tasks.spawn_may_end("b", async { panic!("cause") });
    end.await.unwrap();
    assert_eq!(reason(&halt), "the task 'b' panicked: cause");
}

#[tokio::test]
async fn an_end_halts_the_node_unless_it_is_stopping() {
    let (tasks, halt) = tasks();
    let (stop, running) = watch::channel(false);
    stop.send(true).unwrap();
    tasks.spawn("a", &running, async {}).await.unwrap();
    let (gone, of_a_dropped_node) = watch::channel(false);
    drop(gone);
    tasks
        .spawn("b", &of_a_dropped_node, async {})
        .await
        .unwrap();
    assert!(halt.borrow().is_none());

    stop.send(false).unwrap();
    tasks.spawn("c", &running, async {}).await.unwrap();
    assert_eq!(
        reason(&halt),
        "the task 'c' ended while the node was running"
    );
}

/// A failure that has halted the node and then panics is reported as itself.
#[tokio::test]
async fn the_first_cause_is_kept() {
    let (tasks, halt) = tasks();
    let failure = halt.clone();
    let end = tasks.spawn_may_end("a", async move {
        halt_node(&failure, "the disk is full".into());
        panic!("cannot go on");
    });
    end.await.unwrap();
    assert_eq!(reason(&halt), "the disk is full");
}

#[tokio::test]
async fn a_panic_in_a_task_that_is_waited_for_is_passed_on() {
    let (tasks, halt) = tasks();
    let inner = tokio::spawn(async { panic!("cause") });
    let end = tasks.spawn_may_end("a", async move {
        joined::<()>(inner).await;
    });
    end.await.unwrap();
    assert_eq!(reason(&halt), "the task 'a' panicked: cause");
}

/// The whole node: a panic in the block runner, which holds the ChainDB at that
/// moment, ends `run` with the cause. Nothing is saved from what the panic left.
#[test]
fn a_panic_in_the_block_runner_stops_the_node() {
    with_hang_guard("block_runner_panics", || async {
        let (mut h, target) = node_without_peers(|_| {}).await;
        let marker = {
            let db = h.node.chain_db.read().await;
            db.immutable_dir().unwrap().join("clean")
        };
        h.node.flush_chain_db_for_shutdown().await;
        assert!(marker.exists(), "control: a flush leaves the marker");
        std::fs::remove_file(&marker).unwrap();
        let snapshot = h.node.database_path.join(start_point::LATEST_SNAPSHOT);

        let panics = h.node.panic_for_test.clone();
        let run = async {
            tokio::time::timeout(Duration::from_secs(60), h.node.run())
                .await
                .expect("the node runs on without its block runner")
        };
        let (ended, ()) = tokio::join!(run, async {
            once_up(|| UnixStream::connect(&target.socket)).await;
            // The replay at startup saves one.
            std::fs::remove_file(&snapshot).expect("control: the snapshot is saved here");
            panics.block_runner.notify_one();
        });
        assert_eq!(
            ended.unwrap_err().to_string(),
            "the task 'block runner' panicked: test: the block runner"
        );
        assert!(!marker.exists(), "the ChainDB was flushed");
        assert!(!snapshot.exists(), "a snapshot was saved");
    });
}

/// The whole node: a panic in the forger, in the middle of a check and with the credentials in
/// its hands, ends `run` with the cause.
#[test]
fn a_panic_in_the_forger_stops_the_node() {
    with_hang_guard("forger_panics", || async {
        let (mut h, target) = node_without_peers(|_| {}).await;
        h.enable_forging().await;
        let panics = h.node.panic_for_test.clone();
        let run = async {
            tokio::time::timeout(Duration::from_secs(60), h.node.run())
                .await
                .expect("the node runs on without its forger")
        };
        let (ended, ()) = tokio::join!(run, async {
            once_up(|| UnixStream::connect(&target.socket)).await;
            panics.forger.store(true, Ordering::SeqCst);
        });
        assert_eq!(
            ended.unwrap_err().to_string(),
            "the task 'forging' panicked: test: the forger"
        );
    });
}

/// The whole node: a ChainSync client that panics while it changes what all
/// clients share stops the node. Its own clean-up, which uses the same lock as
/// it unwinds, does not abort the process first.
#[test]
fn a_poisoned_lock_of_the_chainsync_clients_stops_the_node() {
    for jumping in [false, true] {
        with_hang_guard("shared_lock_poisoned", move || async move {
            let (mut h, target) = node_without_peers(|_| {}).await;
            let csj = jumping.then(|| crate::csj::CsjRegistry::new(true, 1));
            h.node.csj = csj.clone();
            let registry = h.node.peer_registry.clone();
            let run = async {
                tokio::time::timeout(Duration::from_secs(60), h.node.run())
                    .await
                    .expect("the node runs on")
            };
            let (ended, ()) = tokio::join!(run, async {
                once_up(|| UnixStream::connect(&target.socket)).await;
                match csj {
                    Some(csj) => csj.poison_for_test(),
                    None => registry.poison_for_test(),
                }
            });
            assert_eq!(
                ended.unwrap_err().to_string(),
                "the task 'sync status' panicked: a ChainSync client panicked while it \
                 changed the state that all clients share"
            );
        });
    }
}

/// The whole node, with one place for a connection of each kind: a panic in the
/// task of a connection closes that connection, frees its place, and nothing else.
#[test]
fn a_panic_in_a_connection_task_ends_only_the_connection() {
    with_hang_guard("connection_panics", || async {
        let (mut h, target) = node_without_peers(|config| {
            config.max_n2c_connections = 1;
            config.accepted_connections_limit = Some(crate::config::AcceptedConnectionsLimit {
                hard_limit: 1,
                soft_limit: 1,
                delay: 0.0,
            });
            config.per_ip_rate_limit_n2n = 1000;
        })
        .await;
        let panics = h.node.panic_for_test.clone();
        let metrics = h.node.metrics.clone();
        let magic = target.magic as u32;
        let peers = async {
            panics.next_connection.store(true, Ordering::SeqCst);
            let mut client = once_up(|| UnixStream::connect(&target.socket)).await;
            assert!(receive(&mut client).await.is_err(), "still open");
            assert!(!panics.next_connection.load(Ordering::SeqCst));
            let hello = proposal(&[(23 | 0x8000, n2c_data(magic, false))]);
            let mut next = UnixStream::connect(&target.socket).await.unwrap();
            send(&mut next, HANDSHAKE, &hello).await;
            assert_reply(receive(&mut next).await, ACCEPT);
            let active = metrics.n2c_connections_active.load(Ordering::Relaxed);
            assert_eq!(active, 1, "the count includes the one that is gone");

            panics.next_connection.store(true, Ordering::SeqCst);
            let mut peer = once_up(|| TcpStream::connect(target.n2n)).await;
            assert!(receive(&mut peer).await.is_err(), "still open");
            assert!(!panics.next_connection.load(Ordering::SeqCst));
            // Its place is free just after the close. Until then the next peer
            // waits in the listen queue.
            let hello = frame(HANDSHAKE, &proposal(&[(14, n2n_data(magic, false))]));
            let mut attempts = 0;
            let reply = loop {
                let mut next = TcpStream::connect(target.n2n).await.unwrap();
                // A refused connection may be closed before we have sent.
                let _ = next.write_all(&hello).await;
                attempts += 1;
                match receive(&mut next).await {
                    Err(_) if attempts < 50 => tokio::time::sleep(Duration::from_millis(100)).await,
                    reply => break reply,
                }
            };
            assert_reply(reply, ACCEPT);
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = peers => {}
        }
    });
}

/// Give `node` a metrics server that runs already, as `main` does.
async fn hand_over_a_metrics_server(node: &mut Node, required: bool) -> StartupProbeEnds {
    node.metrics_host = "127.0.0.1".into();
    node.metrics_port = free_port();
    node.require_metrics = required;
    let liveness = Liveness {
        threshold_secs: 0,
        idle: || None,
    };
    let probe = StartupProbe::start("127.0.0.1", node.metrics_port, true, liveness)
        .await
        .unwrap();
    let (panic, end) = probe.ends_for_test();
    node.startup_probe = Some(probe);
    StartupProbeEnds { panic, end }
}

struct StartupProbeEnds {
    panic: std::sync::Arc<tokio::sync::Notify>,
    end: tokio::task::AbortHandle,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap()
        .port()
}

/// The whole node, with the metrics server that `main` started: its panic stops
/// the node, and with `--require-metrics` its early end does too.
#[test]
fn the_end_of_a_handed_over_metrics_server_stops_the_node() {
    for (required, panics, cause) in [
        (false, true, "panicked: test: the metrics server"),
        (true, true, "panicked: test: the metrics server"),
        (true, false, "ended while the node was running"),
    ] {
        with_hang_guard("handed_over_metrics_server_ends", move || async move {
            let (mut h, target) = node_without_peers(|_| {}).await;
            let server = hand_over_a_metrics_server(&mut h.node, required).await;
            let run = async {
                tokio::time::timeout(Duration::from_secs(60), h.node.run())
                    .await
                    .expect("the node runs on without its metrics server")
            };
            let (ended, ()) = tokio::join!(run, async {
                // The node has taken the server over long before it listens.
                once_up(|| UnixStream::connect(&target.socket)).await;
                assert!(!server.end.is_finished(), "control: the server runs");
                if panics {
                    server.panic.notify_one();
                } else {
                    server.end.abort();
                }
            });
            assert_eq!(
                ended.unwrap_err().to_string(),
                format!("the task 'metrics server' {cause}")
            );
        });
    }
}

/// Without `--require-metrics` the node goes on when that server ends without a
/// panic.
#[test]
fn a_node_that_does_not_require_metrics_outlives_a_handed_over_server() {
    with_hang_guard("handed_over_metrics_server_optional", || async {
        let (mut h, target) = node_without_peers(|_| {}).await;
        let server = hand_over_a_metrics_server(&mut h.node, false).await;
        let halt = h.node.ledger_halt.clone();
        let magic = target.magic as u32;
        let goes_on = async {
            once_up(|| UnixStream::connect(&target.socket)).await;
            server.end.abort();
            while !server.end.is_finished() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            let hello = proposal(&[(23 | 0x8000, n2c_data(magic, false))]);
            let mut client = once_up(|| UnixStream::connect(&target.socket)).await;
            send(&mut client, HANDSHAKE, &hello).await;
            assert_reply(receive(&mut client).await, ACCEPT);
            assert!(halt.borrow().is_none());
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = goes_on => {}
        }
    });
}

/// What the node cannot run without is started as such. A new task belongs in
/// this list, or its start says why not.
#[test]
fn the_long_running_tasks_are_linked() {
    // With the metrics server of the node's own, and with the one of `main`.
    for handed_over in [false, true] {
        with_hang_guard("linked_tasks", move || async move {
            let (mut h, target) = node_without_peers(|_| {}).await;
            h.node.metrics_port = free_port();
            if handed_over {
                hand_over_a_metrics_server(&mut h.node, false).await;
            }
            let started = h.node.linked_tasks.started.clone();
            let mut expected = vec![
                "DNS re-resolution",
                "GSM",
                "apply watchdog",
                "block runner",
                "disk monitor",
                "endorser block fetch",
                "endorser block votes",
                "forging",
                "freeze watchdog",
                "ledger peers",
                "ledger watchdog",
                "mempool sync",
                "metrics server",
                "node-to-client server",
                "node-to-node server",
                "signal handler",
                "snapshot worker",
                "storage watchdog",
                "sync status",
            ];
            if cfg!(unix) {
                expected.push("SIGHUP handler");
            }
            expected.sort_unstable();
            let all = async {
                once_up(|| TcpStream::connect(target.n2n)).await;
                let wait = tokio::time::timeout(Duration::from_secs(60), async {
                    while started.lock().unwrap().len() < expected.len() {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                });
                let _ = wait.await;
                let started: Vec<_> = started.lock().unwrap().iter().copied().collect();
                assert_eq!(started, expected);
            };
            tokio::select! {
                biased;
                r = h.node.run() => panic!("Node::run returned: {r:?}"),
                () = all => {}
            }
        });
    }
}

/// The node goes on without its UTxO RPC server, and counts it.
#[test]
fn a_panic_in_the_rpc_server_does_not_stop_the_node() {
    with_hang_guard("rpc_server_panics", || async {
        let (mut h, target) = node_without_peers(|_| {}).await;
        h.node.rpc_config = Some(dugite_rpc::RpcConfig {
            port: 0,
            ..Default::default()
        });
        let panics = &h.node.panic_for_test;
        panics.rpc_server.store(true, Ordering::SeqCst);
        let (metrics, halt) = (h.node.metrics.clone(), h.node.ledger_halt.clone());
        let magic = target.magic as u32;
        let goes_on = async {
            let failed = || metrics.rpc_server_failed_total.load(Ordering::Relaxed);
            while failed() == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let hello = proposal(&[(23 | 0x8000, n2c_data(magic, false))]);
            let mut client = once_up(|| UnixStream::connect(&target.socket)).await;
            send(&mut client, HANDSHAKE, &hello).await;
            assert_reply(receive(&mut client).await, ACCEPT);
            assert_eq!(failed(), 1);
            assert!(halt.borrow().is_none());
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = goes_on => {}
        }
    });
}

/// A node-to-client connection whose task is gone before the handshake is done,
/// here because the node stops, does not leave the socket open.
#[test]
fn a_client_connection_that_ends_in_its_handshake_is_closed() {
    with_hang_guard("n2c_handshake_dropped", || async {
        let (mut h, target) = node_without_peers(|_| {}).await;
        let halt = h.node.ledger_halt.clone();
        let active = h.node.metrics.clone();
        let (ended, mut client) = tokio::join!(h.node.run(), async {
            let client = once_up(|| UnixStream::connect(&target.socket)).await;
            while active.n2c_connections_active.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // The connection's task waits for the proposal by now.
            tokio::time::sleep(Duration::from_millis(500)).await;
            halt_node(&halt, "a test".into());
            client
        });
        assert_eq!(ended.unwrap_err().to_string(), "a test");
        let closed = tokio::time::timeout(Duration::from_secs(5), receive(&mut client)).await;
        assert!(closed.expect("the socket is still open").is_err());
    });
}
