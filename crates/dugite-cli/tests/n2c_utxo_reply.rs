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
/// How long the test waits for the mock node to finish after the CLI exits. A
/// hang guard, far above what the exchange needs, so CPU load on the host cannot
/// fail it; a mock that never finishes still fails the test.
const SERVER_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

fn fixture(name: &str) -> Vec<u8> {
    fixture_in("n2c_utxo_replies", name)
}

fn fixture_in(dir: &str, name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(dir)
        .join(format!("{name}.hex"));
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    hex::decode(text.trim()).expect("fixture is hex")
}

/// `MsgQuery [3, [0, [2, [1]]]]`: BlockQuery, QueryHardFork `GetCurrentEra`.
const GET_CURRENT_ERA: [u8; 8] = [0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x01];

/// Accept one N2C connection, run the handshake, answer `GetCurrentEra` with `era` (a
/// hard-fork index) and the single UTxO MsgQuery with `reply` (a full `MsgResult`).  Returns
/// the number of UTxO queries answered.
async fn serve_reply(listener: tokio::net::UnixListener, reply: Vec<u8>, era: u8) -> usize {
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
            TAG_QUERY if msg[..] == GET_CURRENT_ERA => {
                // `MsgResult [4, era]`
                sq.send(vec![0x82, 0x04, era]).await.unwrap();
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

/// Run `dugite-cli query <args>` against a Conway server replaying `reply`; return stdout.
fn run_cli(reply: Vec<u8>, args: &[&str]) -> String {
    run_cli_in_era(reply, 6, args)
}

/// As [`run_cli`], against a node whose current era has hard-fork index `era`.
fn run_cli_in_era(reply: Vec<u8>, era: u8, args: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt.block_on(async { tokio::net::UnixListener::bind(&socket).unwrap() });
    let server = rt.spawn(serve_reply(listener, reply, era));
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
        .block_on(async { tokio::time::timeout(SERVER_HANG_GUARD, server).await })
        .expect("the mock node finished within the hang guard")
        .expect("server task");
    assert_eq!(answered, 1, "the CLI sent exactly one UTxO query");
    assert!(
        output.status.success(),
        "dugite-cli query {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

const TX_C: &str = "8ec1382498ff6e73cbbc9da5386b40aa9158a5f3cf30550723b73041235ea451";

/// The tokens of the third output of `output_forms`, as cardano-cli 11.7.0.0 prints them: 24
/// assets under one policy, then one asset under each of 23 policies.
fn output_forms_tokens() -> String {
    let one_policy = (0..24u32).map(|i| (100 + i, 0x10u8, format!("asset{i:02}")));
    let one_asset = (0x11..=0x27u8).map(|p| (1, p, "asset00".to_string()));
    one_policy
        .chain(one_asset)
        .map(|(n, p, name)| format!("{n} {}.{}", hex::encode([p; 28]), hex::encode(name)))
        .collect::<Vec<_>>()
        .join(" + ")
}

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
                "{:<64} {:<4} 3000000 lovelace + {} + TxOutDatumHash",
                "a2".repeat(32),
                1,
                output_forms_tokens()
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
    // cardano-cli 11.7.0.0 prints this sentence, without a line end.
    assert_eq!(stdout, "Reference inputs scripts size is 5126 bytes.");
}

/// The tokens of an output are printed as cardano-cli 11.7.0.0 prints them for this reply: in the
/// text form, `5000000 lovelace + 9 4444.. + 7 4444...aa`. They used to be left out.
#[test]
fn query_utxo_prints_the_tokens_of_an_output() {
    let policy = "44".repeat(28);
    // `{[0202.., 2]: {0: address, 1: [5000000, {policy: {"": 9, aa: 7}}]}}`
    let reply = format!(
        "820481a1825820{}02a200581d60{}01821a004c4b40a1581c{policy}a2400941aa07",
        "02".repeat(32),
        "33".repeat(28)
    );
    let tx_in = format!("{}#2", "02".repeat(32));
    let stdout = run_cli(hex::decode(reply).unwrap(), &["utxo", "--tx-in", &tx_in]);
    let row = stdout.lines().nth(2).unwrap();
    assert!(
        row.contains(&format!("5000000 lovelace + 9 {policy} + 7 {policy}.aa + ")),
        "{row}"
    );
}

/// A UTxO reply `[4, [{txin: output}]]` with one output carrying a PlutusV4 reference script
/// (`#6.24(bytes [4, bytes(de ad be ef)])`).
fn v4_reference_script_reply() -> Vec<u8> {
    let mut v = vec![0x82, 0x04, 0x81, 0xa1, 0x82, 0x58, 0x20];
    v.extend_from_slice(&[0xa1; 32]);
    v.push(0x00);
    v.extend_from_slice(&[0xa3, 0x00, 0x58, 0x1d, 0x61]);
    v.extend_from_slice(&[0xbb; 28]);
    v.extend_from_slice(&[0x01, 0x1a, 0x00, 0x1e, 0x84, 0x80]); // 2_000_000
    v.extend_from_slice(&[
        0x03, 0xd8, 0x18, 0x47, 0x82, 0x04, 0x44, 0xde, 0xad, 0xbe, 0xef,
    ]);
    v
}

/// A Dijkstra node's reply is read as `UTxO DijkstraEra`, as cardano-cli reads it: its outputs
/// may carry a PlutusV4 reference script, which the Conway output decoder refuses
/// (cardano-ledger 95b369053fd3 `eras/conway/impl/src/Cardano/Ledger/Conway/Scripts.hs:100-105`).
#[test]
fn query_against_a_dijkstra_node_reads_a_plutus_v4_reference_script() {
    let a = format!("{}#0", "a1".repeat(32));
    let stdout = run_cli_in_era(
        v4_reference_script_reply(),
        7,
        &["ref-script-size", "--tx-in", &a, "--output-text"],
    );
    assert_eq!(stdout.trim(), "Reference inputs scripts size is 4 bytes.");
    let stdout = run_cli_in_era(v4_reference_script_reply(), 7, &["utxo", "--tx-in", &a]);
    assert_eq!(stdout.lines().skip(2).count(), 1, "{stdout}");
}

/// `dugite-cli query ratify-state` against the node's own `GetRatifyState` reply. The
/// fixtures under `tests/fixtures/n2c_ratify_replies/` are pinned byte for byte to
/// `dugite-node`'s encoder by `n2c_ratify_reply_fixtures_are_the_node_encoders_output`, so a
/// layout drift between the node and this reader fails one of the two tests. `rsEnacted` and
/// `rsExpired` are written by `encodeSeq` / `encodeSet`: indefinite above 23 elements.
/// cardano-cli 11.7.0.0 prints these replies.
#[test]
fn query_ratify_state_reads_the_nodes_reply_at_every_size() {
    for (name, enacted, expired) in [("small", 2u8, 3u8), ("indefinite", 24, 24)] {
        let stdout = run_cli(fixture_in("n2c_ratify_replies", name), &["ratify-state"]);
        let state: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let enacted_ids: Vec<_> = state["enactedGovActions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|action| action["actionId"].clone())
            .collect();
        let id = |byte: u8, ix: u8| serde_json::json!({"govActionIx": ix, "txId": hex::encode([byte; 32])});
        let want: Vec<_> = (1..=enacted).map(|i| id(i, 0)).collect();
        assert_eq!(enacted_ids, want, "{name}");
        // Written ascending by (TxId, ix), whatever order the node held them in.
        let want: Vec<_> = (1..=expired).map(|i| id(0x80 + i, i)).collect();
        assert_eq!(
            state["expiredGovActions"],
            serde_json::json!(want),
            "{name}"
        );
        assert_eq!(state["ratificationDelayed"], true, "{name}");
    }
}
