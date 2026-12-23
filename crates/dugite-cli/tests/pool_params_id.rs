//! `dugite-cli query pool-params --stake-pool-id` reads the id the way cardano-cli does
//! (`Common/Option.hs` L2636-2644): bech32 `pool1...` or hex. An id that is neither, or is
//! not 28 bytes, is an error and never a query for every pool.

use std::process::Command;

use dugite_network::protocol::local_state_query::{
    TAG_ACQUIRED, TAG_ACQUIRE_IMMUTABLE, TAG_ACQUIRE_SPECIFIC, TAG_ACQUIRE_VOLATILE, TAG_DONE,
    TAG_QUERY, TAG_RELEASE,
};

const BIN: &str = env!("CARGO_BIN_EXE_dugite-cli");
const MAGIC: u64 = 1;
/// How long the test waits for the mock node to finish after the CLI exits. A
/// hang guard, far above what the exchange needs, so CPU load on the host cannot
/// fail it; a mock that never finishes still fails the test.
const SERVER_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);
const GET_CURRENT_ERA: [u8; 8] = [0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x01];

/// A node that answers `GetCurrentEra` (Conway) and every other query with an empty
/// `GetPoolState`, and returns the queries it was sent. `cli_exited` fires
/// once the CLI process has exited: a CLI that never connected leaves nothing to
/// serve, so the node returns at once instead of waiting out the hang guard.
async fn serve(
    listener: tokio::net::UnixListener,
    cli_exited: tokio::sync::oneshot::Receiver<()>,
) -> Vec<Vec<u8>> {
    use dugite_network::protocol;
    let accepted = tokio::select! {
        biased;
        accepted = listener.accept() => Some(accepted.unwrap().0),
        _ = cli_exited => None,
    };
    let stream = match accepted {
        Some(stream) => stream,
        // The CLI has exited, so a connection it made is already queued.
        None => match listener.into_std().unwrap().accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(true).unwrap();
                tokio::net::UnixStream::from_std(stream).unwrap()
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Vec::new(),
            Err(e) => panic!("accept: {e}"),
        },
    };
    let mut mux = dugite_network::Mux::new(dugite_network::UnixBearer::new(stream), false);
    let mut hs = mux.subscribe(
        protocol::PROTOCOL_HANDSHAKE,
        dugite_network::Direction::ResponderDir,
        65536,
    );
    let mut sq = mux.subscribe(
        protocol::PROTOCOL_N2C_STATEQUERY,
        dugite_network::Direction::ResponderDir,
        1_048_576,
    );
    let mux_task = tokio::spawn(async move { mux.run().await });
    dugite_network::handshake::run_n2c_handshake_server(
        &mut hs,
        &dugite_network::N2CVersionData::new(MAGIC),
    )
    .await
    .unwrap();
    let mut queries = Vec::new();
    while let Ok(msg) = sq.recv().await {
        let mut d = minicbor::Decoder::new(&msg);
        d.array().unwrap();
        match d.u64().unwrap() {
            TAG_ACQUIRE_SPECIFIC | TAG_ACQUIRE_VOLATILE | TAG_ACQUIRE_IMMUTABLE => {
                let mut out = Vec::new();
                minicbor::Encoder::new(&mut out)
                    .array(1)
                    .unwrap()
                    .u64(TAG_ACQUIRED)
                    .unwrap();
                sq.send(out).await.unwrap();
            }
            TAG_QUERY if msg[..] == GET_CURRENT_ERA => {
                sq.send(vec![0x82, 0x04, 0x06]).await.unwrap();
            }
            TAG_QUERY => {
                queries.push(msg.to_vec());
                // MsgResult [4, [[{}, {}, {}, {}]]]
                sq.send(vec![0x82, 0x04, 0x81, 0x84, 0xa0, 0xa0, 0xa0, 0xa0])
                    .await
                    .unwrap();
            }
            TAG_RELEASE => {}
            TAG_DONE => break,
            other => panic!("unexpected LocalStateQuery message tag {other}"),
        }
    }
    mux_task.abort();
    queries
}

fn run(id: &str) -> (std::process::Output, Vec<Vec<u8>>) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt.block_on(async { tokio::net::UnixListener::bind(&socket).unwrap() });
    let (cli_exited, exited) = tokio::sync::oneshot::channel();
    let server = rt.spawn(serve(listener, exited));
    let output = Command::new(BIN)
        .args([
            "query",
            "pool-params",
            "--stake-pool-id",
            id,
            "--socket-path",
        ])
        .arg(&socket)
        .arg("--testnet-magic")
        .arg(MAGIC.to_string())
        .output()
        .expect("run dugite-cli");
    let _ = cli_exited.send(());
    let queries = rt
        .block_on(async { tokio::time::timeout(SERVER_HANG_GUARD, server).await })
        .expect("the mock node finished within the hang guard")
        .expect("server task");
    (output, queries)
}

/// `MsgQuery [3, [0, [0, [6, [19, [tag258 [id]]]]]]]`'s tail: the set holds exactly `id`. It is in
/// a list of one, the `Just` of GetPoolState, as cardano-cli 11.7.0.0 sends it.
fn asks_only_for(query: &[u8], id: &[u8]) -> bool {
    let mut want = vec![0x82, 0x13, 0x81, 0xd9, 0x01, 0x02, 0x81, 0x58, 0x1c];
    want.extend_from_slice(id);
    query.ends_with(&want)
}

#[test]
fn a_hex_and_a_bech32_pool_id_both_ask_for_that_pool_only() {
    let id = [0x42u8; 28];
    let bech = bech32::encode::<bech32::Bech32>(bech32::Hrp::parse("pool").unwrap(), &id).unwrap();
    for text in [hex::encode(id), bech] {
        let (output, queries) = run(&text);
        assert!(
            output.status.success(),
            "{text}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(queries.len(), 1, "{text}: one query, no GetStakePools");
        assert!(
            asks_only_for(&queries[0], &id),
            "{text}: {:02x?}",
            queries[0]
        );
    }
}

#[test]
fn an_invalid_pool_id_is_an_error_not_a_query_for_every_pool() {
    for bad in ["not-a-pool-id", "zz", "pool1qqqqqqqq", "abcd"] {
        let (output, queries) = run(bad);
        assert!(!output.status.success(), "{bad} was accepted");
        assert!(queries.is_empty(), "{bad}: a query was sent: {queries:?}");
    }
}
