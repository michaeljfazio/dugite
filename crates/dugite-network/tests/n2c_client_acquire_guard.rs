//! `N2CClient` never sends a LocalStateQuery `MsgQuery` from `StIdle`.
//!
//! cardano-node answers a query sent before `MsgAcquire` by closing the bearer, which the
//! caller sees as "mux: bearer closed" with no hint of the cause. The client refuses to send
//! one and says why.

use dugite_network::protocol::local_state_query::{
    TAG_ACQUIRED, TAG_ACQUIRE_VOLATILE, TAG_DONE, TAG_QUERY, TAG_RELEASE, TAG_RESULT,
};
use dugite_network::protocol::{PROTOCOL_HANDSHAKE, PROTOCOL_N2C_STATEQUERY};

const MAGIC: u64 = 1;

/// A responder that records every LocalStateQuery message tag it receives.
async fn serve(listener: tokio::net::UnixListener) -> Vec<u64> {
    let (stream, _) = listener.accept().await.unwrap();
    let mut mux = dugite_network::Mux::new(dugite_network::UnixBearer::new(stream), false);
    let mut hs = mux.subscribe(
        PROTOCOL_HANDSHAKE,
        dugite_network::Direction::ResponderDir,
        65536,
    );
    let mut sq = mux.subscribe(
        PROTOCOL_N2C_STATEQUERY,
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
    let mut seen = Vec::new();
    while let Ok(msg) = sq.recv().await {
        let mut d = minicbor::Decoder::new(&msg);
        d.array().unwrap();
        let tag = d.u64().unwrap();
        seen.push(tag);
        let mut out = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut out);
        match tag {
            TAG_ACQUIRE_VOLATILE => {
                enc.array(1).unwrap().u64(TAG_ACQUIRED).unwrap();
            }
            TAG_QUERY => {
                enc.array(2)
                    .unwrap()
                    .u64(TAG_RESULT)
                    .unwrap()
                    .array(0)
                    .unwrap();
            }
            TAG_RELEASE => continue,
            TAG_DONE => break,
            other => panic!("unexpected tag {other}"),
        }
        sq.send(out).await.unwrap();
    }
    mux_task.abort();
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_needs_an_acquire_and_does_not_outlive_its_release() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(serve(listener));
    let mut client = dugite_network::N2CClient::connect(&socket, MAGIC)
        .await
        .unwrap();

    let err = client.query_era_history().await.unwrap_err().to_string();
    assert!(err.contains("acquire"), "{err}");
    assert!(client.query_era().await.is_err());
    assert!(client.query_system_start().await.is_err());
    assert!(client.query_block_no().await.is_err());

    client.acquire().await.unwrap();
    client
        .query_era_history()
        .await
        .expect("sent after the acquire");
    client.release().await.unwrap();
    assert!(
        client.query_era_history().await.is_err(),
        "after the release"
    );
    client.done().await.unwrap();

    let seen = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("server finished")
        .unwrap();
    // Acquire, one query, release, done: the refused queries never reached the wire.
    assert_eq!(
        seen,
        [TAG_ACQUIRE_VOLATILE, TAG_QUERY, TAG_RELEASE, TAG_DONE]
    );
}
