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
/// How long the test waits for the mock node to finish after the CLI exits. A
/// hang guard, far above what the exchange needs, so CPU load on the host cannot
/// fail it; a mock that never finishes still fails the test.
const SERVER_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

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

/// A node replaying `scenario`; returns the queries it was asked. `cli_exited` fires once the
/// CLI process has exited: a CLI that never connected (a bad clock value) leaves nothing to
/// serve, so the node returns at once instead of waiting out the hang guard.
async fn serve(
    listener: tokio::net::UnixListener,
    scenario: &'static str,
    cli_exited: tokio::sync::oneshot::Receiver<()>,
) -> Vec<String> {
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

/// Run `dugite-cli query tip` against a node replaying `scenario`, the clock pinned to `now`
/// (the raw value of `DUGITE_CLI_NOW_UNIX_SECS`); returns the process output and the queries sent.
fn run_tip(scenario: &'static str, now: &str) -> (std::process::Output, Vec<String>) {
    run_tip_with(scenario, now, &[])
}

fn run_tip_with(
    scenario: &'static str,
    now: &str,
    args: &[&str],
) -> (std::process::Output, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt.block_on(async { tokio::net::UnixListener::bind(&socket).unwrap() });
    let (cli_exited, exited) = tokio::sync::oneshot::channel();
    let server = rt.spawn(serve(listener, scenario, exited));
    let output = Command::new(BIN)
        .env("DUGITE_CLI_NOW_UNIX_SECS", now)
        .args(["query", "tip", "--socket-path"])
        .arg(&socket)
        .arg("--testnet-magic")
        .arg(MAGIC.to_string())
        .args(args)
        .output()
        .expect("run dugite-cli");
    let _ = cli_exited.send(());
    let asked = rt
        .block_on(async { tokio::time::timeout(SERVER_HANG_GUARD, server).await })
        .expect("the mock node finished within the hang guard")
        .expect("server task");
    (output, asked)
}

fn query_tip(scenario: &'static str, now_unix: u64) -> (serde_json::Value, Vec<String>) {
    let (output, asked) = run_tip(scenario, &now_unix.to_string());
    assert!(
        output.status.success(),
        "query tip failed in {scenario}: {} (asked {asked:?})",
        String::from_utf8_lossy(&output.stderr)
    );
    (serde_json::from_slice(&output.stdout).expect("JSON"), asked)
}

/// A clock at or before the system start has `sb <= 0`: no percentage. That only WARNS
/// ("Sync progress unavailable", Run.hs L291-294) and the rest of the tip is still printed,
/// exit 0, with no `syncProgress`. A clock value that is not a number is an error.
#[test]
fn query_tip_warns_and_omits_sync_progress_for_a_clock_before_system_start() {
    let (output, _) = run_tip("byron_k40", "1666655000");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Warning: Sync progress unavailable"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(json.get("syncProgress").is_none());
    assert_eq!(json["epoch"], 3);
    assert_eq!(json["slot"], 1234);
    let (output, _) = run_tip("byron_k40", "not-a-number");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("DUGITE_CLI_NOW_UNIX_SECS"));
}

/// At Origin (`GetChainPoint` answers `[]`, `GetChainBlockNo` `[0]`) there is no block, hash or
/// slot to print. The names and values are what cardano-cli 11.7.0.0 printed for these replies,
/// less `syncProgress`, which depends on the clock.
#[test]
fn query_tip_at_origin_has_no_block_hash_or_slot() {
    let (json, asked) = query_tip("origin", 1_700_000_000);
    assert_eq!(asked.len(), 5, "{asked:?}");
    let mut fields = json.as_object().unwrap().clone();
    assert_eq!(fields.remove("syncProgress").unwrap(), "0.00");
    let expected =
        serde_json::json!({"epoch": 0, "era": "Conway", "slotInEpoch": 0, "slotsToEpochEnd": 400});
    assert_eq!(serde_json::Value::Object(fields), expected);
}

/// `fixtures/n2c_command_lines.json`: what cardano-cli 11.7.0.0 wrote for these replies. The sync
/// progress of the origin is 0.00 at both clocks, and there is none past the horizon.
#[test]
fn query_tip_writes_yaml_and_files_as_cardano_cli_does() {
    let recorded = include_str!("fixtures/n2c_command_lines.json");
    let recorded: serde_json::Value = serde_json::from_str(recorded).unwrap();
    let cases = recorded["tip"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let scenario = match case["replies"].as_str().unwrap() {
            "origin" => "origin",
            "past_horizon" => "past_horizon",
            other => panic!("{other}"),
        };
        let args = case["args"].as_array().unwrap().iter();
        let mut args: Vec<&str> = args.map(|arg| arg.as_str().unwrap()).collect();
        let wanted = case["stdout"].as_str().unwrap();
        let (output, _) = run_tip_with(scenario, "1700000000", &args);
        assert!(output.status.success(), "{scenario}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), wanted);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tip");
        args.extend(["--out-file", file.to_str().unwrap()]);
        let (output, _) = run_tip_with(scenario, "1700000000", &args);
        assert!(output.status.success(), "{scenario}");
        assert_eq!(case["stdout_with_out_file"], "");
        assert!(output.stdout.is_empty(), "{scenario}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), wanted);
    }
}

/// cardano-cli prints nothing and exits 1 when the reply to any of its five queries is missing
/// or does not decode; only an epoch past the horizon and the sync progress are optional.
#[test]
fn query_tip_fails_when_a_reply_does_not_decode() {
    for scenario in ["undecodable_block_no", "undecodable_history"] {
        let (output, _) = run_tip(scenario, "1700000000");
        assert_eq!(output.status.code(), Some(1), "{scenario}");
        assert!(output.stdout.is_empty(), "{scenario}");
    }
}

/// A tip slot past the era history's horizon (Run.hs L265-277): one stderr warning
/// "Epoch unavailable: Past horizon: ..." and only block, hash and slot on stdout.
#[test]
fn query_tip_past_the_horizon_prints_only_the_chain_tip() {
    let (output, asked) = run_tip("past_horizon", "1666700000");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        asked.iter().all(|q| !q.starts_with("UNEXPECTED")),
        "{asked:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr
            .lines()
            .filter(|l| l.starts_with("Warning: Epoch unavailable: Past horizon:"))
            .count(),
        1,
        "{stderr}"
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["block", "hash", "slot"]);
    assert_eq!(json["slot"], 5000);
}

/// A Byron ledger with k = 40: 400-slot epochs, not the mainnet 21,600. Tip slot 1,234 is
/// epoch 3, slot 34 of it, 366 to go.
#[test]
fn query_tip_works_in_a_byron_era_with_a_small_k() {
    // System start 2022-10-25T00:00:00Z = 1,666,656,000; slot 1,234 at 20 s is +24,680 s.
    const START: u64 = 1_666_656_000;
    const TIP_REL: u64 = 24_680;
    // The tip lags the clock by 2 s: within cardano-cli's 600 s tolerance, so 100.00.
    let (json, asked) = query_tip("byron_k40", START + TIP_REL + 2);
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
    // Times are RELATIVE TO SYSTEM START (`Run.hs` L283-289). Clock at +1,024,680 s:
    //   sa = 24,680 + 1 = 24,681;  sb = 1,024,680 + 1 = 1,024,681;  ua = min (sa + 600) sb = 25,281
    //   pc = 25,281 / 1,024,681 * 100 = 2.4672  ->  "2.47"
    let (json, _) = query_tip("byron_k40", START + 1_024_680);
    assert_eq!(json["syncProgress"], "2.47");
}

/// Two 400-slot Byron epochs, then 1,000-slot Shelley epochs from slot 800: tip slot 5,500 is
/// epoch 2 + 4 = 6, slot 700 of it. No `GetEpochNo` is asked: the era history answers.
#[test]
fn query_tip_derives_the_epoch_from_the_era_history_after_byron() {
    // 800 Byron slots at 20 s = 16,000 s, then 4,700 Shelley slots at 1 s.
    const START: u64 = 1_666_656_000;
    const TIP_REL: u64 = 16_000 + 4_700;
    let (json, asked) = query_tip("shelley", START + TIP_REL);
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
    // Clock at +1,020,700 s: sa = 20,701, sb = 1,020,701, ua = 21,301;
    // pc = 21,301 / 1,020,701 * 100 = 2.0869  ->  "2.09"
    let (json, _) = query_tip("shelley", START + 1_020_700);
    assert_eq!(json["syncProgress"], "2.09");
}
