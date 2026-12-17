//! `dugite-cli query stake-distribution | era-history | slot-number` against a mock node
//! that enforces LocalStateQuery's state machine the way cardano-node does.
//!
//! The mock answers a `MsgQuery` only after a `MsgAcquire`; a query sent from `StIdle`
//! ends the protocol (cardano-node closes the bearer, which the client reports as
//! `mux: bearer closed`). Replies come from `tests/fixtures/`: `n2c_tip_replies` and
//! `n2c_stake_distr_replies` are the node's real encoder output, pinned by `dugite-node`
//! tests (`n2c_tip_reply_fixtures_are_the_node_encoders_output`,
//! `n2c_stake_distribution_reply_fixture_is_the_node_encoders_output`).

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

fn fixture(dir: &str, scenario: &str, name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(dir)
        .join(scenario)
        .join(format!("{name}.hex"));
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    hex::decode(text.trim()).expect("fixture is hex")
}

/// `MsgQuery` bodies the commands send and the reply each gets.
struct Script(Vec<(Vec<u8>, Vec<u8>)>);

/// What the mock saw, in order. `QUERY_BEFORE_ACQUIRE` and `UNEXPECTED ..` end the session
/// the way a real node would.
async fn serve(listener: tokio::net::UnixListener, script: Script) -> Vec<String> {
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
    let mut acquired = false;
    while let Ok(msg) = sq.recv().await {
        let mut d = minicbor::Decoder::new(&msg);
        d.array().unwrap();
        match d.u64().unwrap() {
            TAG_ACQUIRE_SPECIFIC | TAG_ACQUIRE_VOLATILE | TAG_ACQUIRE_IMMUTABLE => {
                acquired = true;
                asked.push("acquire".to_string());
                let mut out = Vec::new();
                minicbor::Encoder::new(&mut out)
                    .array(1)
                    .unwrap()
                    .u64(TAG_ACQUIRED)
                    .unwrap();
                sq.send(out).await.unwrap();
            }
            TAG_QUERY => {
                if !acquired {
                    asked.push("QUERY_BEFORE_ACQUIRE".to_string());
                    break;
                }
                match script.0.iter().find(|(q, _)| msg[..] == **q) {
                    Some((q, reply)) => {
                        asked.push(format!("query {}", hex::encode(q)));
                        sq.send(reply.clone()).await.unwrap();
                    }
                    None => {
                        asked.push(format!("UNEXPECTED {}", hex::encode(&msg)));
                        break;
                    }
                }
            }
            TAG_RELEASE => {
                acquired = false;
                asked.push("release".to_string());
            }
            TAG_DONE => break,
            other => panic!("unexpected LocalStateQuery message tag {other}"),
        }
    }
    mux_task.abort();
    asked
}

/// `GetCurrentEra`, `GetSystemStart`, `GetInterpreter` and the era-6 `GetStakeDistribution2`.
fn query_bytes(name: &str) -> Vec<u8> {
    match name {
        "era" => vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x01],
        "history" => vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x00],
        "system_start" => vec![0x82, 0x03, 0x81, 0x01],
        // `MsgQuery [3, [0, [0, [6, [37]]]]]`: BlockQuery, QueryIfCurrent, era 6, tag 37.
        "stake_distribution2" => vec![
            0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x81, 0x18, 0x25,
        ],
        other => panic!("{other}"),
    }
}

fn tip_fixture(name: &str) -> Vec<u8> {
    fixture("n2c_tip_replies", "shelley", name)
}

/// Run `dugite-cli query <args>` against a mock node answering `script`.
fn run(args: &[&str], script: Script) -> (std::process::Output, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt.block_on(async { tokio::net::UnixListener::bind(&socket).unwrap() });
    let server = rt.spawn(serve(listener, script));
    let output = Command::new(BIN)
        .arg("query")
        .args(args)
        .arg("--socket-path")
        .arg(&socket)
        .arg("--testnet-magic")
        .arg(MAGIC.to_string())
        .output()
        .expect("run dugite-cli");
    let asked = match rt.block_on(async { tokio::time::timeout(SERVER_HANG_GUARD, server).await }) {
        Ok(joined) => joined.expect("server task"),
        Err(_) => vec!["SERVER TIMED OUT".to_string()],
    };
    (output, asked)
}

fn stake_distribution_script(reply: Vec<u8>) -> Script {
    Script(vec![
        (query_bytes("era"), tip_fixture("era")),
        (query_bytes("stake_distribution2"), reply),
    ])
}

fn pool_distr_fixture() -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/n2c_stake_distr_replies/two_pools.hex");
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

fn history_script() -> Script {
    Script(vec![
        (query_bytes("history"), tip_fixture("history")),
        (query_bytes("system_start"), tip_fixture("system_start")),
    ])
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf8")
}

/// Output captured from cardano-cli 11.0.0.0 (`cardano-cli latest query stake-distribution`)
/// against this very mock node and fixture; the 11.7.0.0 source for the writer is quoted at
/// each renderer (`Query/Run.hs` L1381-1415).
const JSON_EXPECTED: &str = "{
    \"pool1yg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyczjpls\": {
        \"denominator\": 4,
        \"numerator\": 3
    },
    \"pool1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zdqn7r6\": {
        \"denominator\": 4,
        \"numerator\": 1
    }
}";
const TEXT_EXPECTED: &str =
    "                           PoolId                                 Stake frac
------------------------------------------------------------------------------
pool1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zdqn7r6   2.500e-1
pool1yg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyczjpls   7.500e-1
";
const YAML_EXPECTED: &str = "pool1yg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyczjpls:
  denominator: 4
  numerator: 3
pool1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zdqn7r6:
  denominator: 4
  numerator: 1
";

#[test]
fn stake_distribution_matches_cardano_cli_in_every_format() {
    for (flag, expected) in [
        (None, JSON_EXPECTED),
        (Some("--output-json"), JSON_EXPECTED),
        (Some("--output-text"), TEXT_EXPECTED),
        (Some("--output-yaml"), YAML_EXPECTED),
    ] {
        let mut args = vec!["stake-distribution"];
        args.extend(flag);
        let (output, asked) = run(&args, stake_distribution_script(pool_distr_fixture()));
        assert!(
            output.status.success(),
            "{flag:?}: {} ({asked:?})",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(stdout(&output), expected, "{flag:?}");
        // acquire, GetCurrentEra, then the era-6 `[37]`: never tag 4, 5 or 21.
        assert!(asked.len() >= 3, "{asked:?}");
        assert_eq!(asked[0], "acquire");
        assert!(asked[2].ends_with(&hex::encode(query_bytes("stake_distribution2"))));
    }
}

/// A reply that is not a `PoolDistr` is an error. Each of these used to print a
/// distribution of zeros (the reader defaulted every field it could not decode).
#[test]
fn stake_distribution_refuses_a_reply_that_is_not_a_pool_distr() {
    let good = pool_distr_fixture();
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    // `[4, [ 0 ]]`: a bare integer where the PoolDistr array belongs.
    cases.push(("not an array", vec![0x82, 0x04, 0x81, 0x00]));
    // The pool map holds a pool whose stake is a string.
    let mut wrong_fraction = good.clone();
    let at = wrong_fraction
        .windows(2)
        .position(|w| w == [0xd8, 0x1e])
        .unwrap();
    wrong_fraction[at] = 0x61; // tag 30 -> text(1)
    cases.push(("fraction is not a rational", wrong_fraction));
    // A pool id one byte short (`58 1c` -> `58 1b`), with its payload shortened to match.
    let mut short_id = good.clone();
    let at = short_id.windows(2).position(|w| w == [0x58, 0x1c]).unwrap();
    short_id[at + 1] = 0x1b;
    short_id.remove(at + 2);
    cases.push(("pool id is 27 bytes", short_id));
    // `IndividualPoolStake` with two fields instead of three.
    let mut two_fields = good.clone();
    let at = two_fields
        .windows(3)
        .position(|w| w == [0x83, 0xd8, 0x1e])
        .unwrap();
    two_fields[at] = 0x82;
    cases.push(("IndividualPoolStake is array(2)", two_fields));
    // Total active stake 0 (a `NonZero Coin`).
    let mut zero_total = good[..good.len() - 5].to_vec();
    zero_total.push(0x00);
    cases.push(("zero total", zero_total));
    for (name, reply) in cases {
        let t = std::time::Instant::now();
        let (output, asked) = run(&["stake-distribution"], stake_distribution_script(reply));
        let _ = (t, asked);
        assert!(
            !output.status.success(),
            "{name}: accepted: {}",
            stdout(&output)
        );
        assert!(
            stdout(&output).is_empty(),
            "{name}: printed {}",
            stdout(&output)
        );
    }
}

/// cardano-cli writes `textEnvelopeToJSON Nothing eraHistory`; its `cborHex` is the node's
/// own reply, byte for byte (checked against cardano-cli 11.0.0.0 on this fixture).
#[test]
fn era_history_acquires_first_and_writes_the_text_envelope() {
    let (output, asked) = run(&["era-history"], history_script());
    assert!(
        output.status.success(),
        "{} ({asked:?})",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        asked.first().map(String::as_str),
        Some("acquire"),
        "{asked:?}"
    );
    let reply = hex::encode(&tip_fixture("history")[2..]);
    assert_eq!(
        stdout(&output),
        format!(
            "{{\n    \"type\": \"EraHistory\",\n    \"description\": \"\",\n    \"cborHex\": \"{reply}\"\n}}"
        )
    );
}

/// 2022-10-25T00:30:00Z is 1,800 s after the fixture's system start: slot 90 at 20 s a slot
/// (cardano-cli 11.0.0.0 prints `90`, no newline). Second era: slot 800 starts at 16,000 s,
/// then 1 s slots.
#[test]
fn slot_number_acquires_first_and_matches_cardano_cli() {
    let (output, asked) = run(
        &["slot-number", "--utc-time", "2022-10-25T00:30:00Z"],
        history_script(),
    );
    assert!(
        output.status.success(),
        "{} ({asked:?})",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        asked.first().map(String::as_str),
        Some("acquire"),
        "{asked:?}"
    );
    assert_eq!(stdout(&output), "90");
    // 16,000 + 4,700 s: Shelley slot 800 + 4,700.
    let (output, _) = run(
        &["slot-number", "--utc-time", "2022-10-25T05:45:00Z"],
        history_script(),
    );
    assert_eq!(stdout(&output), "5500");
}

/// A node that closes the bearer on a query sent before `MsgAcquire` must never be given
/// one: `era-history` and `slot-number` used to connect and query immediately.
#[test]
fn no_query_is_sent_before_the_acquire() {
    for args in [
        vec!["era-history"],
        vec!["slot-number", "--utc-time", "2022-10-25T00:30:00Z"],
        vec!["stake-distribution"],
    ] {
        let (_, asked) = run(&args, {
            let mut s = history_script();
            s.0.extend(stake_distribution_script(pool_distr_fixture()).0);
            s
        });
        assert!(
            !asked.iter().any(|a| a == "QUERY_BEFORE_ACQUIRE"),
            "{args:?}: {asked:?}"
        );
    }
}
