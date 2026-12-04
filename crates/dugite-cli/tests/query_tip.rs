//! `dugite-cli query tip` against the node's own replies, in a Byron and a Shelley-era ledger.
//!
//! cardano-cli's `runQueryTipCmd` builds the tip from `GetCurrentEra`, `GetInterpreter`,
//! `GetChainBlockNo`, `GetChainPoint` and `GetSystemStart` and derives epoch, slotInEpoch and
//! slotsToEpochEnd from `slotToEpoch tipSlot eraHistory`; it never sends an era-specific
//! (`QueryIfCurrent`) query, so it works through the Byron phase of a sync. The replies under
//! `tests/fixtures/n2c_tip_replies/` are the node's real encoder output, pinned by
//! `dugite-node`'s `n2c_tip_reply_fixtures_are_the_node_encoders_output`. The mock server below
//! answers exactly those five queries and fails the test on anything else.

use std::path::Path;
use std::process::Command;

use dugite_network::protocol::local_state_query::{
    TAG_ACQUIRED, TAG_ACQUIRE_IMMUTABLE, TAG_ACQUIRE_SPECIFIC, TAG_ACQUIRE_VOLATILE, TAG_DONE,
    TAG_QUERY, TAG_RELEASE,
};

const BIN: &str = env!("CARGO_BIN_EXE_dugite-cli");
const MAGIC: u64 = 1;

fn fixture(scenario: &str, name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/n2c_tip_replies")
        .join(scenario)
        .join(format!("{name}.hex"));
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    hex::decode(text.trim()).expect("fixture is hex")
}

/// The five queries `query tip` may send, as `MsgQuery` bodies, with their fixture names.
const QUERIES: [(&str, &[u8]); 5] = [
    ("era", &[0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x01]),
    ("history", &[0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x00]),
    ("block_no", &[0x82, 0x03, 0x81, 0x02]),
    ("point", &[0x82, 0x03, 0x81, 0x03]),
    ("system_start", &[0x82, 0x03, 0x81, 0x01]),
];

async fn serve(listener: tokio::net::UnixListener, scenario: &'static str) -> Vec<String> {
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
    let mut asked = Vec::new();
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
            TAG_QUERY => match QUERIES.iter().find(|(_, q)| msg[..] == **q) {
                Some((name, _)) => {
                    asked.push((*name).to_string());
                    sq.send(fixture(scenario, name)).await.unwrap();
                }
                None => {
                    asked.push(format!("UNEXPECTED {}", hex::encode(&msg)));
                    // An era-specific query to a Byron ledger ends the protocol in cardano-node.
                    break;
                }
            },
            TAG_RELEASE => {}
            TAG_DONE => break,
            other => panic!("unexpected LocalStateQuery message tag {other}"),
        }
    }
    mux_task.abort();
    asked
}

/// Run `dugite-cli query tip` against a node replaying `scenario`; returns the JSON it printed
/// and the queries it sent.
fn query_tip(scenario: &'static str, now_unix: u64) -> (serde_json::Value, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt.block_on(async { tokio::net::UnixListener::bind(&socket).unwrap() });
    let server = rt.spawn(serve(listener, scenario));
    let output = Command::new(BIN)
        .env("DUGITE_CLI_NOW_UNIX_SECS", now_unix.to_string())
        .args(["query", "tip", "--socket-path"])
        .arg(&socket)
        .arg("--testnet-magic")
        .arg(MAGIC.to_string())
        .output()
        .expect("run dugite-cli");
    let asked = rt
        .block_on(async { tokio::time::timeout(std::time::Duration::from_secs(10), server).await })
        .expect("server finished")
        .expect("server task");
    assert!(
        output.status.success(),
        "query tip failed in {scenario}: {} (asked {asked:?})",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = serde_json::from_slice(&output.stdout).expect("JSON");
    (json, asked)
}

/// A Byron ledger with k = 40: 400-slot epochs, not the mainnet 21,600. Tip slot 1,234 is
/// epoch 3, slot 34 of it, 366 to go.
#[test]
fn query_tip_works_in_a_byron_era_with_a_small_k() {
    // System start 2022-10-25T00:00:00Z = 1,666,656,000; slot 1,234 at 20 s is +24,680 s.
    const TIP: u64 = 1_666_656_000 + 24_680;
    // The tip lags the clock by 2 s: within cardano-cli's 600 s tolerance, so 100.00.
    let (json, asked) = query_tip("byron_k40", TIP + 2);
    assert!(
        asked.iter().all(|q| !q.starts_with("UNEXPECTED")),
        "an era-specific query was sent to a Byron ledger: {asked:?}"
    );
    assert_eq!(json["era"], "Byron");
    assert_eq!(json["slot"], 1234);
    assert_eq!(json["block"], 321);
    assert_eq!(json["hash"], "cd".repeat(32));
    assert_eq!(json["epoch"], 3);
    assert_eq!(json["slotInEpoch"], 34);
    assert_eq!(json["slotsToEpochEnd"], 366);
    assert_eq!(json["syncProgress"], "100.00");
    // A lag of 1,000,000 s: `(tip + 1 + 600) / (now + 1) * 100`, exactly cardano-cli's value.
    let (json, _) = query_tip("byron_k40", TIP + 1_000_000);
    assert_eq!(json["syncProgress"], "99.94");
}

/// Two 400-slot Byron epochs, then 1,000-slot Shelley epochs from slot 800: tip slot 5,500 is
/// epoch 2 + 4 = 6, slot 700 of it. No `GetEpochNo` is asked: the era history answers.
#[test]
fn query_tip_derives_the_epoch_from_the_era_history_after_byron() {
    // 800 Byron slots at 20 s = 16,000 s, then 4,700 Shelley slots at 1 s.
    const TIP: u64 = 1_666_656_000 + 16_000 + 4_700;
    let (json, asked) = query_tip("shelley", TIP);
    assert!(
        asked.iter().all(|q| !q.starts_with("UNEXPECTED")),
        "unexpected query: {asked:?}"
    );
    assert_eq!(json["era"], "Conway");
    assert_eq!(json["slot"], 5500);
    assert_eq!(json["epoch"], 6);
    assert_eq!(json["slotInEpoch"], 700);
    assert_eq!(json["slotsToEpochEnd"], 300);
    assert_eq!(json["syncProgress"], "100.00");
    let (json, _) = query_tip("shelley", TIP + 1_000_000);
    assert_eq!(json["syncProgress"], "99.94");
}
