//! `dugite-cli query utxo` and `query ref-script-size` against the node's own N2C replies.
//!
//! The replies under `tests/fixtures/n2c_utxo_replies/` are what a dugite node sends: they
//! are produced end to end and pinned byte for byte by `dugite-node`'s
//! `n2c_utxo_reply_fixtures_are_the_node_encoders_output`.  Here a server built from the same
//! `dugite-network` handshake and mux replays them over a Unix socket, and the real binary
//! is run against it, so the whole client path is exercised: connect, handshake, acquire,
//! query, decode and print.
//!
//! The node writes outputs as Haskell's `EncCBOR (BabbageTxOut era)` does (cardano-ledger
//! f649f975 `eras/babbage/impl/src/Cardano/Ledger/Babbage/TxOut.hs:501-506`): the Shelley
//! `[address, value]`, the Alonzo `[address, value, datum_hash]`, or the Babbage map.  The
//! CLI used to read only the map, so these commands failed against a node with "unexpected
//! type array".

use std::path::Path;
use std::process::Command;

use dugite_network::protocol::local_state_query::{
    TAG_ACQUIRED, TAG_ACQUIRE_IMMUTABLE, TAG_ACQUIRE_SPECIFIC, TAG_ACQUIRE_VOLATILE, TAG_DONE,
    TAG_QUERY, TAG_RELEASE,
};

const BIN: &str = env!("CARGO_BIN_EXE_dugite-cli");
const MAGIC: u64 = 1;

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/n2c_utxo_replies")
        .join(format!("{name}.hex"));
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    hex::decode(text.trim()).expect("fixture is hex")
}

/// Accept one N2C connection, run the handshake, and answer the single LocalStateQuery
/// MsgQuery with `reply` (a full `MsgResult`).  Returns the number of queries answered.
async fn serve_reply(listener: tokio::net::UnixListener, reply: Vec<u8>) -> usize {
    use dugite_network::protocol;
    let (stream, _) = listener.accept().await.unwrap();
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
    let mut answered = 0;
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
            TAG_QUERY => {
                sq.send(reply.clone()).await.unwrap();
                answered += 1;
            }
            TAG_RELEASE => {}
            TAG_DONE => break,
            other => panic!("unexpected LocalStateQuery message tag {other}"),
        }
    }
    mux_task.abort();
    answered
}

/// Run `dugite-cli query <args>` against a server replaying `reply`; return stdout.
fn run_cli(reply: Vec<u8>, args: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt.block_on(async { tokio::net::UnixListener::bind(&socket).unwrap() });
    let server = rt.spawn(serve_reply(listener, reply));
    let output = Command::new(BIN)
        .arg("query")
        .args(args)
        .arg("--socket-path")
        .arg(&socket)
        .arg("--testnet-magic")
        .arg(MAGIC.to_string())
        .output()
        .expect("run dugite-cli");
    let answered = rt
        .block_on(async { tokio::time::timeout(std::time::Duration::from_secs(10), server).await })
        .expect("server finished")
        .expect("server task");
    assert_eq!(answered, 1, "the CLI sent exactly one query");
    assert!(
        output.status.success(),
        "dugite-cli query {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

const TX_C: &str = "8ec1382498ff6e73cbbc9da5386b40aa9158a5f3cf30550723b73041235ea451";

#[test]
fn query_utxo_prints_every_output_form_the_node_sends() {
    let a = format!("{}#0", "a1".repeat(32));
    let b = format!("{}#1", "a2".repeat(32));
    let c = format!("{TX_C}#0");
    let stdout = run_cli(
        fixture("output_forms"),
        &["utxo", "--tx-in", &a, "--tx-in", &b, "--tx-in", &c],
    );
    let rows: Vec<&str> = stdout.lines().skip(2).collect();
    assert_eq!(
        rows,
        vec![
            format!("{TX_C:<64} {:<4} 40000000 lovelace + TxOutDatumNone", 0),
            format!(
                "{:<64} {:<4} 2000000 lovelace + TxOutDatumNone",
                "a1".repeat(32),
                0
            ),
            format!(
                "{:<64} {:<4} 3000000 lovelace + TxOutDatumHash",
                "a2".repeat(32),
                1
            ),
        ]
    );
}

#[test]
fn query_utxo_prints_an_indefinite_utxo_map() {
    let ins: Vec<String> = (1..=26u8)
        .map(|i| format!("{}#{i}", hex::encode([i; 32])))
        .collect();
    let mut args = vec!["utxo"];
    for i in &ins {
        args.push("--tx-in");
        args.push(i);
    }
    let stdout = run_cli(fixture("many_utxos"), &args);
    assert_eq!(stdout.lines().skip(2).count(), 26);
}

#[test]
fn query_ref_script_size_counts_the_native_scripts_original_bytes() {
    // The same three inputs the fixture's reply answers.
    let a = format!("{}#0", "a1".repeat(32));
    let b = format!("{}#1", "a2".repeat(32));
    let c = format!("{TX_C}#0");
    let stdout = run_cli(
        fixture("output_forms"),
        &[
            "ref-script-size",
            "--tx-in",
            &a,
            "--tx-in",
            &b,
            "--tx-in",
            &c,
            "--output-text",
        ],
    );
    // The real script a5dd2449… is 5126 bytes as written on chain.
    assert_eq!(stdout.trim(), "5126");
}
