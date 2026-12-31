//! `dugite-cli query stake-distribution | era-history | slot-number | leadership-schedule |
//! utxo | kes-period-info | protocol-state | stake-address-info`
//! against a mock node that enforces LocalStateQuery's state machine the way cardano-node
//! does.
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

/// A `MsgQuery` body that the command sends, and the reply to it.
type Exchange = (Vec<u8>, Vec<u8>);

/// The exchanges of LocalStateQuery, and those of LocalTxMonitor.
#[derive(Clone)]
struct Script(Vec<Exchange>);

/// What the mock saw, in order. `QUERY_BEFORE_ACQUIRE` and `UNEXPECTED ..` end the session
/// the way a real node would.
async fn serve(listener: tokio::net::UnixListener, magic: u64, script: Script) -> Vec<String> {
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
    let mut monitor = mux.subscribe(
        protocol::PROTOCOL_N2C_TXMONITOR,
        dugite_network::Direction::ResponderDir,
        1_048_576,
    );
    let mux_task = tokio::spawn(async move { mux.run().await });
    let monitored = tokio::spawn({
        let script = script.clone();
        async move {
            let mut asked = Vec::new();
            while let Ok(msg) = monitor.recv().await {
                if let Some((_, reply)) = script.0.iter().find(|(asked, _)| msg[..] == **asked) {
                    asked.push(format!("monitor {}", hex::encode(&msg)));
                    monitor.send(reply.clone()).await.unwrap();
                }
            }
            asked
        }
    });
    dugite_network::handshake::run_n2c_handshake_server(
        &mut hs,
        &dugite_network::N2CVersionData::new(magic),
    )
    .await
    .unwrap();
    let mut asked = Vec::new();
    let mut acquired = false;
    while let Ok(msg) = sq.recv().await {
        let mut d = minicbor::Decoder::new(&msg);
        d.array().unwrap();
        match d.u64().unwrap() {
            tag @ (TAG_ACQUIRE_SPECIFIC | TAG_ACQUIRE_VOLATILE | TAG_ACQUIRE_IMMUTABLE) => {
                acquired = true;
                asked.push(match tag {
                    TAG_ACQUIRE_IMMUTABLE => "acquire immutable tip".to_string(),
                    _ => "acquire".to_string(),
                });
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
                        // Half a message: the client waits for the rest as long as the
                        // connection is open, as cardano-cli does. So the node ends it.
                        if minicbor::Decoder::new(reply).skip().is_err() {
                            break;
                        }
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
    asked.extend(monitored.await.unwrap());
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
        // `[3, [0, [0, [6, [27, cold, hot, statuses]]]]]`: three empty tagged sets.
        "committee_state" => vec![
            0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x84, 0x18, 0x1b, 0xd9, 0x01, 0x02,
            0x80, 0xd9, 0x01, 0x02, 0x80, 0xd9, 0x01, 0x02, 0x80,
        ],
        other => panic!("{other}"),
    }
}

fn tip_fixture(name: &str) -> Vec<u8> {
    fixture("n2c_tip_replies", "shelley", name)
}

/// Run `dugite-cli query <args>` against a mock node answering `script`.
fn run(args: &[&str], script: Script) -> (std::process::Output, Vec<String>) {
    run_in(Path::new("."), args, script)
}

/// [`run`] in the working directory `cwd`.
fn run_in(cwd: &Path, args: &[&str], script: Script) -> (std::process::Output, Vec<String>) {
    let magic = MAGIC.to_string();
    run_on(
        MAGIC,
        cwd,
        &[args, &["--testnet-magic", &magic]].concat(),
        script,
    )
}

/// [`run_in`] against a node of the network `magic`; `args` name the network.
fn run_on(
    magic: u64,
    cwd: &Path,
    args: &[&str],
    script: Script,
) -> (std::process::Output, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt.block_on(async { tokio::net::UnixListener::bind(&socket).unwrap() });
    let server = rt.spawn(serve(listener, magic, script));
    // A command in the words of cardano-cli, or a query without that word.
    let output = Command::new(BIN)
        .current_dir(cwd)
        .args((args[0] != "dijkstra").then_some("query"))
        .args(args)
        .arg("--socket-path")
        .arg(&socket)
        .output()
        .expect("run dugite-cli");
    let asked = rt
        .block_on(async { tokio::time::timeout(SERVER_HANG_GUARD, server).await })
        .expect("the mock node finished within the hang guard")
        .expect("server task");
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

/// The mock saw the acquire first, which it acknowledged, and then `query`,
/// which it answered.
fn assert_answered(case: &str, asked: &[String], query: &str) {
    assert_eq!(
        asked.first().map(String::as_str),
        Some("acquire"),
        "{case}: {asked:?}"
    );
    let query = format!("query {}", hex::encode(query_bytes(query)));
    assert!(asked.contains(&query), "{case}: no {query} in {asked:?}");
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
        let (output, asked) = run(&["stake-distribution"], stake_distribution_script(reply));
        // The refusal is of this reply: it was asked for and sent.
        assert_answered(name, &asked, "stake_distribution2");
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

/// `GetCurrentEra` answered with `era`, and `GetCurrentPParams` in that era with `reply`.
fn protocol_parameters(era: u8, reply: Vec<u8>) -> (std::process::Output, Vec<String>) {
    let query = vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, era, 0x81, 0x03];
    run(
        &["protocol-parameters"],
        Script(vec![
            (query_bytes("era"), vec![0x82, 0x04, era]),
            (query, reply),
        ]),
    )
}

/// The `.json` files are what cardano-cli 11.7.0.0 (`latest query protocol-parameters`)
/// printed for the `.hex` replies, one for each shape of `PParams` up to Conway. The Conway
/// reply holds a ratio without a finite decimal (1/3) and a cost model of an unknown language.
/// The Dijkstra pair is from cardano-node 12.0.1 and cardano-cli 12.0.0.0 on preview, epoch 1525.
#[test]
fn protocol_parameters_are_what_cardano_cli_prints() {
    for (name, era) in [
        ("shelley", 1),
        ("alonzo", 4),
        ("babbage", 5),
        ("conway", 6),
        ("dijkstra", 7),
    ] {
        let (output, asked) = protocol_parameters(era, fixture("n2c_pparams_replies", "", name));
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{name}: {stderr} ({asked:?})");
        let expected = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/n2c_pparams_replies")
            .join(format!("{name}.json"));
        assert_eq!(
            stdout(&output),
            std::fs::read_to_string(expected).unwrap(),
            "{name}"
        );
    }
}

/// cardano-cli exits 1 for each of these. They used to print mainnet's parameters, or zeros,
/// with exit code 0.
#[test]
fn protocol_parameters_that_cannot_be_read_are_an_error() {
    let good = fixture("n2c_pparams_replies", "", "conway");
    // `[4, [array(31), 44, ..]]`: the fee per byte becomes a text of one character.
    assert_eq!(good[3..7], [0x98, 0x1f, 0x18, 0x2c]);
    let mut a_text = good.clone();
    a_text[5] = 0x61;
    let mut one_too_few = good.clone();
    one_too_few[4] = 0x1e;
    let cases = [
        ("the fee is a text", a_text),
        ("30 fields", one_too_few),
        ("the reply ends early", good[..good.len() - 1].to_vec()),
        ("not a list", vec![0x82, 0x04, 0x81, 0x61, 0x78]),
        ("empty list", vec![0x82, 0x04, 0x81, 0x80]),
    ];
    for (name, reply) in cases {
        let (output, _) = protocol_parameters(6, reply);
        assert_eq!(output.status.code(), Some(1), "{name}");
        assert_eq!(stdout(&output), "", "{name}");
    }
    // The node ends the connection instead of answering.
    let script = Script(vec![(query_bytes("era"), tip_fixture("era"))]);
    let (output, asked) = run(&["protocol-parameters"], script);
    assert!(
        asked.iter().any(|a| a.starts_with("UNEXPECTED")),
        "{asked:?}"
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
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
            "{{\n    \"type\": \"EraHistory\",\n    \"description\": \"\",\n    \"cborHex\": \"{reply}\"\n}}\n"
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
    let (output, _) = run(&["slot-number", "2022-10-25T05:45:00Z"], history_script());
    assert_eq!(stdout(&output), "5500");
}

/// A node that closes the bearer on a query sent before `MsgAcquire` must never be given
/// one: `era-history` and `slot-number` used to connect and query immediately.
#[test]
fn no_query_is_sent_before_the_acquire() {
    for (args, query) in [
        (vec!["era-history"], "history"),
        (
            vec!["slot-number", "--utc-time", "2022-10-25T00:30:00Z"],
            "history",
        ),
        (vec!["stake-distribution"], "stake_distribution2"),
    ] {
        let (_, asked) = run(&args, {
            let mut s = history_script();
            s.0.extend(stake_distribution_script(pool_distr_fixture()).0);
            s
        });
        // "No query before the acquire" holds for a CLI that sends nothing:
        // first require the exchange itself.
        assert_answered(&format!("{args:?}"), &asked, query);
        assert!(
            !asked.iter().any(|a| a == "QUERY_BEFORE_ACQUIRE"),
            "{args:?}: {asked:?}"
        );
    }
}

/// Query and reply of `tests/fixtures/n2c_leadership_replies/<name>.hex`, both written by
/// `dugite-node`'s `n2c_leadership_reply_fixtures_are_the_node_encoders_output`.
fn leadership_exchange(name: &str) -> (Vec<u8>, Vec<u8>) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/n2c_leadership_replies")
        .join(format!("{name}.hex"));
    let text = std::fs::read_to_string(&path).unwrap();
    let (query, reply) = text.trim().split_once(' ').unwrap();
    (hex::decode(query).unwrap(), hex::decode(reply).unwrap())
}

/// The `leadership-schedule` output and what the mock was asked. The VRF key is the first
/// test key of RFC 8032; the genesis has k = 4 and f = 0.05, a stability window of 320 slots.
fn leadership_schedule(
    extra: &[&str],
    edit: impl FnOnce(&mut Vec<Exchange>),
) -> (std::process::Output, Vec<String>) {
    leadership_schedule_with("0.05", extra, edit)
}

fn leadership_schedule_with(
    active_slots_coeff: &str,
    extra: &[&str],
    edit: impl FnOnce(&mut Vec<Exchange>),
) -> (std::process::Output, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let genesis = dir.path().join("shelley-genesis.json");
    std::fs::write(
        &genesis,
        format!(
            r#"{{"activeSlotsCoeff": {active_slots_coeff}, "securityParam": 4,
                "epochLength": 1000, "slotLength": 1, "systemStart": "2022-10-25T00:00:00Z",
                "networkMagic": 1}}"#
        ),
    )
    .unwrap();
    let vrf = dir.path().join("vrf.skey");
    std::fs::write(&vrf, vrf_signing_key("VrfSigningKey_PraosVRF")).unwrap();
    let mut script: Vec<_> = [
        "era",
        "history",
        "point",
        "epoch",
        "chain_dep_state",
        "stake_snapshots",
        "pool_distr2",
    ]
    .map(leadership_exchange)
    .into();
    edit(&mut script);
    let mut args = vec![
        "leadership-schedule",
        "--genesis",
        genesis.to_str().unwrap(),
        "--vrf-signing-key-file",
        vrf.to_str().unwrap(),
    ];
    args.extend(extra);
    run(&args, Script(script))
}

fn vrf_signing_key(key_type: &str) -> String {
    format!(
        r#"{{"type": "{key_type}", "description": "", "cborHex": "5840{}{}"}}"#,
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
    )
}

const LEADER_POOL_HEX: &str = "11111111111111111111111111111111111111111111111111111111";
const LEADER_POOL_BECH32: &str = "pool1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zdqn7r6";

/// What cardano-cli 11.7.0.0 (the one shipped with cardano-node 11.2.4, git rev
/// 206291115de9cc2c6661827e60748468062f421b) printed for `latest query leadership-schedule
/// --stake-pool-id 1111.. --current|--next --output-*`, with the key and genesis of
/// [`leadership_schedule`], from a responder that played the replies of
/// `n2c_leadership_replies`. For `--next` it reads the mark snapshot out of the whole epoch
/// state, which was `dugite-node`'s encoding of the same state.
///
/// Epoch 6 is slots 4,800 to 5,799 and epoch 7 is 5,800 to 6,799, after two Byron epochs.
fn cardano_cli_output(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cardano_cli_leadership_schedule")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn leadership_schedule_prints_what_cardano_cli_prints() {
    for (pool, epoch, format, file) in [
        (LEADER_POOL_HEX, "--current", None, "current.json"),
        (
            LEADER_POOL_BECH32,
            "--current",
            Some("--output-json"),
            "current.json",
        ),
        (
            LEADER_POOL_HEX,
            "--current",
            Some("--output-text"),
            "current.txt",
        ),
        (
            LEADER_POOL_HEX,
            "--current",
            Some("--output-yaml"),
            "current.yaml",
        ),
        (LEADER_POOL_HEX, "--next", None, "next.json"),
        (
            LEADER_POOL_BECH32,
            "--next",
            Some("--output-json"),
            "next.json",
        ),
        (LEADER_POOL_HEX, "--next", Some("--output-text"), "next.txt"),
        (
            LEADER_POOL_HEX,
            "--next",
            Some("--output-yaml"),
            "next.yaml",
        ),
    ] {
        let mut args = vec!["--stake-pool-id", pool, epoch];
        args.extend(format);
        let (output, asked) = leadership_schedule(&args, |_| {});
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{file}: {stderr} ({asked:?})");
        assert_eq!(stdout(&output), cardano_cli_output(file), "{file}");
        assert_eq!(stderr, "", "{file}");
    }
}

/// Rewrites the tip of the `point` reply, slot 5,500 (`19 15 7c`).
fn set_tip(script: &mut [(Vec<u8>, Vec<u8>)], slot: u16) {
    let reply = &mut script[2].1;
    let at = reply
        .windows(3)
        .position(|w| w == [0x19, 0x15, 0x7c])
        .unwrap();
    reply[at + 1..at + 3].copy_from_slice(&slot.to_be_bytes());
}

/// With f = 1 a pool leads every slot, so the schedule is the epoch itself: its first and
/// last slot are in it and the slots next to them are not (cardano-cli 11.7.0.0 prints the
/// same 1,000 slots for each).
#[test]
fn leadership_schedule_covers_the_epoch_from_its_first_slot_to_its_last() {
    for (epoch, first, last) in [("--current", 4_800, 5_799), ("--next", 5_800, 6_799)] {
        let args = ["--stake-pool-id", LEADER_POOL_HEX, epoch];
        // The stability window is 4k/f = 16 slots here: `--next` needs a later tip.
        let (output, asked) = leadership_schedule_with("1.0", &args, |s| set_tip(s, 5_790));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{epoch}: {stderr} ({asked:?})");
        let schedule: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        let slots: Vec<u64> = schedule
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["slotNumber"].as_u64().unwrap())
            .collect();
        assert_eq!(slots, (first..=last).collect::<Vec<u64>>(), "{epoch}");
    }
}

/// The stability window divides by the coefficient, so 0 must not get that far. The security
/// parameter 0 is refused with it.
#[test]
fn leadership_schedule_refuses_a_genesis_without_active_slots() {
    let dir = tempfile::tempdir().unwrap();
    let genesis = dir.path().join("shelley-genesis.json");
    let vrf = dir.path().join("vrf.skey");
    std::fs::write(&vrf, vrf_signing_key("VrfSigningKey_PraosVRF")).unwrap();
    for (coefficient, k, message) in [
        ("0", 4, "Invalid activeSlotsCoeff in genesis"),
        ("0.0", 4, "Invalid activeSlotsCoeff in genesis"),
        ("0", 0, "Invalid activeSlotsCoeff in genesis"),
        ("0.05", 0, "Missing securityParam in genesis"),
    ] {
        let start = "2022-10-25T00:00:00Z";
        let text = format!(
            r#"{{"activeSlotsCoeff": {coefficient}, "securityParam": {k}, "systemStart": "{start}"}}"#
        );
        std::fs::write(&genesis, text).unwrap();
        let args = [
            "--genesis",
            genesis.to_str().unwrap(),
            "--vrf-signing-key-file",
            vrf.to_str().unwrap(),
            "--stake-pool-id",
            LEADER_POOL_HEX,
            "--current",
        ];
        refused_before_the_socket("leadership-schedule", &args, message);
    }
}

/// The pool can also be named by its key. The pool id is what cardano-cli's `stake-pool id`
/// prints for this key; every query and reply of the script is moved to it.
#[test]
fn leadership_schedule_takes_the_pool_from_its_cold_key() {
    const COLD_KEY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const COLD_KEY_BECH32: &str =
        "pool_vk16adfsqvzky9t042tlmfujeq88g8wzuhnm2nzxfd0qgdx3ac82ydq4ar4y4";
    const POOL: &str = "35dedd2982a03cf39e7dce03c839994ffdec2ec6b04f1cf2d40e61a3";
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("cold.vkey");
    std::fs::write(
        &file,
        format!(
            r#"{{"type": "StakePoolVerificationKey_ed25519", "description": "",
                "cborHex": "5820{COLD_KEY}"}}"#
        ),
    )
    .unwrap();
    // An extended key is the key and its chain code; the pool id is the key's alone.
    let extended = format!("{COLD_KEY}{}", "07".repeat(32));
    for selector in [
        ["--cold-verification-key-file", file.to_str().unwrap()],
        ["--stake-pool-verification-key", COLD_KEY],
        ["--stake-pool-verification-key", COLD_KEY_BECH32],
        ["--stake-pool-verification-extended-key", &extended],
    ] {
        for (epoch, expected) in [("--current", "current.json"), ("--next", "next.json")] {
            let args = [selector[0], selector[1], epoch];
            let (output, asked) = leadership_schedule(&args, |script| {
                for (query, reply) in script {
                    for bytes in [query, reply] {
                        if let Some(at) = bytes.windows(28).position(|w| w == [0x11; 28]) {
                            bytes[at..at + 28].copy_from_slice(&hex::decode(POOL).unwrap());
                        }
                    }
                }
            });
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{args:?}: {stderr} ({asked:?})");
            assert_eq!(stdout(&output), cardano_cli_output(expected), "{args:?}");
        }
    }
}

/// `--out-file` holds the same bytes, and nothing is printed.
#[test]
fn leadership_schedule_out_file_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("schedule.json");
    let args = ["--stake-pool-id", LEADER_POOL_HEX, "--current"];
    let (printed, _) = leadership_schedule(&args, |_| {});
    let mut args = args.to_vec();
    args.extend(["--out-file", out.to_str().unwrap()]);
    let (output, _) = leadership_schedule(&args, |_| {});
    assert!(output.status.success());
    assert_eq!((output.stdout.len(), output.stderr.len()), (0, 0));
    assert_eq!(std::fs::read(&out).unwrap(), printed.stdout);
}

/// Every refusal exits 1 with its reason on stderr and prints no schedule.
#[test]
fn leadership_schedule_refuses_without_a_schedule() {
    let refused = |args: &[&str], edit: fn(&mut Vec<Exchange>), why: &str| {
        let (output, asked) = leadership_schedule(args, edit);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr} ({asked:?})");
        assert_eq!(stdout(&output), "");
        assert!(stderr.contains(why), "{stderr} ({asked:?})");
    };
    let next = ["--stake-pool-id", LEADER_POOL_HEX, "--next"];
    // GetCurrentEra answers Babbage, era 5.
    refused(
        &next,
        |script| *script[0].1.last_mut().unwrap() = 5,
        "This query is not supported in the era: Babbage",
    );
    // The tip at slot 5,479 = 5,799 - 320; 5,500 is `19 15 7c`.
    refused(
        &next,
        |script| set_tip(script, 5_479),
        "Current slot: SlotNo 5479",
    );
    // The evolving nonce equals the candidate: `01..` becomes `02..`.
    refused(
        &next,
        |script| {
            let reply = &mut script[4].1;
            let at = reply.windows(32).position(|w| w == [1; 32]).unwrap();
            reply[at..at + 32].fill(2);
        },
        "Candidate nonce is still evolving",
    );
    // A pool without stake: left out of the reply, or (`--next`, before protocol version 11)
    // in the mark snapshot with 0.
    let no_stake = format!("The stake pool: \"{LEADER_POOL_HEX}\" has no stake");
    refused(
        &["--stake-pool-id", LEADER_POOL_HEX, "--current"],
        |script| script[6].1 = hex::decode("82048182a01a3b9aca00").unwrap(),
        &no_stake,
    );
    refused(
        &next,
        |script| {
            script[5].1 = hex::decode("82048184a01a4190ab001a3b9aca001a35a4e900").unwrap();
        },
        &no_stake,
    );
    refused(
        &next,
        |script| {
            script[5].1 = hex::decode(format!(
                "82048184a1581c{LEADER_POOL_HEX}830000001a4190ab001a3b9aca001a35a4e900"
            ))
            .unwrap();
        },
        &no_stake,
    );
}

/// A signing key of another role is refused before the node is asked: there is none here.
#[test]
fn leadership_schedule_refuses_a_key_that_is_not_a_vrf_key() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("vrf.skey"),
        vrf_signing_key("KesSigningKey_ed25519_kes_2^6"),
    )
    .unwrap();
    let output = Command::new(BIN)
        .current_dir(dir.path())
        .args(["query", "leadership-schedule", "--genesis", "none.json"])
        .args(["--vrf-signing-key-file", "vrf.skey", "--current"])
        .args(["--stake-pool-id", LEADER_POOL_HEX])
        .args(["--socket-path", "no-node", "--testnet-magic", "1"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("VrfSigningKey_PraosVRF"), "{stderr}");
}

/// `--current` or `--next` must be given, as in cardano-cli (`pWhichLeadershipSchedule`).
#[test]
fn leadership_schedule_needs_an_epoch_choice() {
    let output = Command::new(BIN)
        .args(["query", "leadership-schedule", "--genesis", "g"])
        .args(["--vrf-signing-key-file", "v", "--stake-pool-id", "p"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The error itself, not only the usage line.
    assert!(
        stderr.contains("not provided:\n  <--current|--next>\n"),
        "{stderr}"
    );
}

/// One output format and one way to name the pool: clap refuses two before anything is read.
#[test]
fn leadership_schedule_refuses_two_formats_or_two_pools() {
    for (first, second) in [
        (vec!["--output-json"], vec!["--output-text"]),
        (vec!["--output-text"], vec!["--output-yaml"]),
        (
            vec!["--stake-pool-id", LEADER_POOL_HEX],
            vec!["--cold-verification-key-file", "cold.vkey"],
        ),
    ] {
        let mut args = vec!["query", "leadership-schedule", "--genesis", "g"];
        args.extend(["--vrf-signing-key-file", "v", "--current"]);
        args.extend(&first);
        args.extend(&second);
        if first[0] != "--stake-pool-id" {
            args.extend(["--stake-pool-id", LEADER_POOL_HEX]);
        }
        let output = Command::new(BIN).args(&args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("cannot be used with")
                && stderr.contains(first[0])
                && stderr.contains(second[0]),
            "{args:?}: {stderr}"
        );
    }
}

/// `GetUTxOByAddress` takes a `Set Addr`: one address is a set of one, never bare bytes.
/// These are the bytes cardano-cli sends for this address (there inside `GetCBOR`).
#[test]
fn utxo_by_address_asks_for_a_set() {
    const ADDRESS: &str = "addr_test1vz09v9yfxguvlp0zsnrpa3tdtm7el8xufp3m5lsm7qxzclgmzkket";
    let query = hex::decode(
        "82038200820082068206d9010281581d609e5614893238cf85e284c61ec56d5efd9f9cdc4863ba7e1bf00c2c7d",
    )
    .unwrap();
    let reply = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/n2c_utxo_replies/empty.hex"),
    )
    .unwrap();
    let (output, asked) = run(
        &["utxo", "--address", ADDRESS],
        Script(vec![
            (query_bytes("era"), tip_fixture("era")),
            (query.clone(), hex::decode(reply.trim()).unwrap()),
        ]),
    );
    assert!(
        output.status.success(),
        "{} ({asked:?})",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(asked.contains(&format!("query {}", hex::encode(query))));
}

/// The pool queries, byte for byte as cardano-cli 11.0.0.0 writes them for the same arguments
/// (captured from its socket; it wraps them in `GetCBOR`, `[9, ..]`, which is left out here).
/// The ids are a `Set`: ascending and without repeats, whatever the order on the command line.
#[test]
fn pool_queries_are_the_bytes_cardano_cli_sends() {
    let one = "11".repeat(28);
    let two = "22".repeat(28);
    let (one, two) = (one.as_str(), two.as_str());
    let bech32 = "pool1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zdqn7r6";
    let id = "--stake-pool-id";
    for (args, query) in [
        (
            vec!["pool-state", id, two, id, one, id, two],
            format!("83182881d9010282581c{one}581c{two}f4"),
        ),
        (
            vec!["pool-state", id, one],
            format!("83182881d9010281581c{one}f4"),
        ),
        (vec!["pool-state", "--all-stake-pools"], "83182880f4".into()),
        (vec!["stake-snapshot", "--all-stake-pools"], "821480".into()),
        (
            vec!["stake-snapshot", id, two, id, one],
            format!("821481d9010282581c{one}581c{two}"),
        ),
        (
            vec!["pool-params", id, two, id, one],
            format!("83182881d9010282581c{one}581c{two}f4"),
        ),
        (
            vec!["stake-snapshot", id, one],
            format!("821481d9010281581c{one}"),
        ),
        (
            vec!["stake-snapshot", id, bech32],
            format!("821481d9010281581c{one}"),
        ),
        (
            vec!["spo-stake-distribution", "--spo-key-hash", one],
            format!("82181ed9010281581c{one}"),
        ),
        (
            vec!["spo-stake-distribution", "--all-spos"],
            "82181ed9010280".into(),
        ),
    ] {
        // No reply: the mock node records the query and hangs up.
        let (_, asked) = run(
            &args,
            Script(vec![(query_bytes("era"), tip_fixture("era"))]),
        );
        let wanted = format!("UNEXPECTED 8203820082008206{query}");
        assert!(asked.contains(&wanted), "{args:?}: {asked:?}");
    }
}

/// `fixtures/n2c_small_replies.json`: a reply that cannot be read is never printed as 0, as an
/// empty text or as `DefaultNo`.
#[test]
fn small_queries_print_what_cardano_cli_prints() {
    let small = include_str!("fixtures/n2c_small_replies.json");
    assert_eq!(prints_what_cardano_cli_prints(small), (12, 13));
}

/// `fixtures/n2c_gov_replies.json`: every kind of governance action, vote, relay and future
/// parameters, lists and maps of 24 entries (without a length), and replies with a value the
/// ledger cannot hold or a key twice.
#[test]
fn governance_queries_print_what_cardano_cli_prints() {
    let gov = include_str!("fixtures/n2c_gov_replies.json");
    assert_eq!(prints_what_cardano_cli_prints(gov), (15, 34));
}

/// `fixtures/n2c_pool_state_12.json`, of cardano-cli 12.0.0.0: `pool-state` and `leios-committee`
/// with BLS keys and without, and replies that the ledger's decoder refuses.
#[test]
fn queries_of_version_24_print_what_cardano_cli_12_prints() {
    let pools = include_str!("fixtures/n2c_pool_state_12.json");
    assert_eq!(prints_what_cardano_cli_prints(pools), (25, 20));
}

/// `fixtures/n2c_utxo_queries.json`: outputs with every kind of address, value, datum and reference
/// script in each output form (a native script in CBOR that is not the ledger's too, which
/// cardano-cli writes anew), the selection of addresses, inputs and DReps, and replies that are
/// not a UTxO.
#[test]
fn utxo_and_drep_queries_print_what_cardano_cli_prints() {
    let utxo = include_str!("fixtures/n2c_utxo_queries.json");
    assert_eq!(prints_what_cardano_cli_prints(utxo), (25, 7));
}

/// `fixtures/n2c_utxo_eras.json`: a node from Shelley to Babbage. Each era has its own fields, and
/// what it cannot have is refused.
#[test]
fn utxo_output_is_that_of_the_era_of_the_node() {
    let eras = include_str!("fixtures/n2c_utxo_eras.json");
    assert_eq!(prints_what_cardano_cli_prints(eras), (22, 15));
}

/// `fixtures/n2c_chained_replies.json`: commands that ask again with the first reply. A pool in the
/// stake distribution of the pools has the DRep of its reward account. The account is that of the
/// pool's current parameters: a pool that is retired or has only future parameters has `null`.
#[test]
fn queries_with_a_second_question_print_what_cardano_cli_prints() {
    let chained = include_str!("fixtures/n2c_chained_replies.json");
    assert_eq!(prints_what_cardano_cli_prints(chained), (16, 3));
}

/// `fixtures/n2c_yaml_replies.json`: the commands that write YAML, for replies of the other fixtures.
#[test]
fn queries_print_the_yaml_of_cardano_cli() {
    let yaml = include_str!("fixtures/n2c_yaml_replies.json");
    assert_eq!(prints_what_cardano_cli_prints(yaml), (24, 0));
}

/// The texts with control characters in the fixtures, a pool of preprod among them, in the other
/// formats. cardano-cli escapes them as `\u001b` in JSON; U+007F to U+009F it prints as they are.
#[test]
fn a_text_from_the_chain_brings_no_control_character_to_the_terminal() {
    let recorded = [
        include_str!("fixtures/n2c_yaml_replies.json"),
        include_str!("fixtures/n2c_pool_state_12.json"),
    ];
    let recorded = recorded.map(|cases| -> serde_json::Value {
        let mut cases: serde_json::Value = serde_json::from_str(cases).unwrap();
        cases["cases"].take()
    });
    let bytes = |value: &serde_json::Value| hex::decode(value.as_str().unwrap()).unwrap();
    let is_unsafe = |c: char| c.is_control() && c != '\n';
    let mut seen = 0;
    for case in recorded.iter().flat_map(|cases| cases.as_array().unwrap()) {
        // libyaml writes ESC as `\e`.
        if !case["stdout"]
            .as_str()
            .is_some_and(|text| text.contains(r"\e["))
        {
            continue;
        }
        let mut args = args_of(case);
        assert_eq!(args.pop(), Some("--output-yaml"));
        let script = Script(vec![
            (query_bytes("era"), tip_fixture("era")),
            (bytes(&case["query"]), bytes(&case["reply"])),
        ]);
        let (output, asked) = run(&args, script);
        assert!(output.status.success(), "{args:?}: {asked:?}");
        let json = stdout(&output);
        assert!(!json.contains(is_unsafe), "{json:?}");
        assert!(json.contains(r"\u001b["), "{json}");
        assert!(json.contains(r"\u009b"), "{json}");
        serde_json::from_str::<serde_json::Value>(&json).unwrap();
        seen += 1;
    }
    assert_eq!(seen, 2);
}

/// `fixtures/n2c_command_lines.json`: what cardano-cli 11.7.0.0 sent or printed for a command line.
fn recorded_command_lines(section: &str) -> Vec<serde_json::Value> {
    let recorded = include_str!("fixtures/n2c_command_lines.json");
    let recorded: serde_json::Value = serde_json::from_str(recorded).unwrap();
    let lines = recorded[section].as_array().unwrap().clone();
    assert!(!lines.is_empty(), "{section}");
    lines
}

fn args_of(case: &serde_json::Value) -> Vec<&str> {
    let args = case["args"].as_array().unwrap().iter();
    args.map(|arg| arg.as_str().unwrap()).collect()
}

/// cardano-cli acquires on one connection to learn the era and on a second one for the query. The
/// option decides the second. protocol-parameters and tx-mempool have no such option there.
#[test]
fn a_query_asks_for_the_tip_of_the_command_line() {
    for case in recorded_command_lines("acquire") {
        let args = args_of(&case);
        let script = Script(vec![(query_bytes("history"), tip_fixture("history"))]);
        let (output, asked) = run(&args, script);
        assert!(output.status.success(), "{args:?}: {asked:?}");
        let wanted = match case["query_connection"].as_str().unwrap() {
            "8108" => "acquire",
            "810a" => "acquire immutable tip",
            other => panic!("{other}"),
        };
        assert_eq!(asked[0], wanted, "{args:?}: {asked:?}");
    }
    let both = ["--volatile-tip", "--immutable-tip"];
    refused_before_the_socket("era-history", &both, "cannot be used with");
    for command in ["protocol-parameters", "tx-mempool"] {
        for option in both {
            refused_before_the_socket(command, &[option], "unexpected argument");
        }
    }
}

/// A `Set` has the tag 258 from Conway on. A node in an earlier era refuses it: the query is read
/// with `LC.fromEraCBOR @era` (ouroboros-consensus 5.5.0.0 `Shelley/Ledger/Query.hs` L843, L852),
/// that is at the lowest protocol version of the era, 7 for Babbage. Below 9, `decodeSet`
/// (cardano-ledger 95b369053fd3 `Binary/Decoding/Decoder.hs` L942-951) is
/// `Set.fromList <$> decodeCollection decodeListLenOrIndef valueDecoder`, which has no `allowTag`.
#[test]
fn utxo_queries_tag_a_set_from_conway_on() {
    for case in recorded_command_lines("utxo_sets") {
        let args = args_of(&case);
        let era = u8::try_from(case["era"].as_u64().unwrap()).unwrap();
        // No reply: the mock node records the query and hangs up.
        let script = Script(vec![(query_bytes("era"), vec![0x82, 0x04, era])]);
        let (_, asked) = run(&args, script);
        let wanted = format!("UNEXPECTED {}", case["query"].as_str().unwrap());
        assert!(asked.contains(&wanted), "{args:?}, era {era}: {asked:?}");
    }
}

/// With `--out-file` cardano-cli prints nothing, and the file holds what it prints without.
#[test]
fn protocol_parameters_out_file_is_silent() {
    for case in recorded_command_lines("protocol_parameters_out_file") {
        assert_eq!(case["out_file_is_stdout"], true);
        let replies = case["replies"].as_str().unwrap();
        let reply = fixture("n2c_pparams_replies", "", replies);
        let script = Script(vec![
            (query_bytes("era"), tip_fixture("era")),
            (hex::decode("82038200820082068103").unwrap(), reply),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut args = vec!["protocol-parameters"];
        args.extend(args_of(&case));
        let (printed, _) = run(&args, script.clone());
        assert!(printed.status.success() && !printed.stdout.is_empty());
        args.extend(["--out-file", "parameters"]);
        let (output, _) = run_in(dir.path(), &args, script);
        assert!(output.status.success(), "{args:?}");
        assert_eq!(
            stdout(&output),
            case["stdout_with_out_file"].as_str().unwrap()
        );
        let file = std::fs::read(dir.path().join("parameters")).unwrap();
        assert_eq!(file, printed.stdout, "{args:?}");
    }
}

/// `fixtures/n2c_ledger_peers.json`: also relays and numbers in forms that cardano-cli refuses.
#[test]
fn ledger_peer_snapshot_prints_what_cardano_cli_prints() {
    let peers = include_str!("fixtures/n2c_ledger_peers.json");
    assert_eq!(prints_what_cardano_cli_prints(peers), (25, 19));
}

/// `fixtures/n2c_committee_state/filters.json`: the question of each selection of members.
#[test]
fn committee_state_asks_for_the_members_that_cardano_cli_asks_for() {
    let filters = include_str!("fixtures/n2c_committee_state/filters.json");
    assert_eq!(prints_what_cardano_cli_prints(filters), (10, 0));
}

/// cardano-cli 11.7.0.0 reads a key file of the option's own type only, and a key or a hash as an
/// option in hex only.
#[test]
fn committee_state_reads_its_key_files_and_refuses_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    for role in ["Cold", "Hot"] {
        let key = format!(
            r#"{{"type": "ConstitutionalCommittee{role}VerificationKey_ed25519", "description": "", "cborHex": "5820{}"}}"#,
            "11".repeat(32)
        );
        std::fs::write(dir.path().join(role), key).unwrap();
    }
    let member = "d90102818200581c8cf0020fd6584f7b130db5ca0229c51f934821a2eb07c1df512d8aca";
    let none = "d9010280";
    for (option, own, other, sets) in [
        (
            "--cold-verification-key-file",
            "Cold",
            "Hot",
            format!("{member}{none}"),
        ),
        ("--hot-key-file", "Hot", "Cold", format!("{none}{member}")),
    ] {
        // No reply: the mock node records the query and hangs up.
        let script = Script(vec![(query_bytes("era"), tip_fixture("era"))]);
        let (_, asked) = run_in(dir.path(), &["committee-state", option, own], script);
        let wanted = format!("UNEXPECTED 820382008200820684181b{sets}{none}");
        assert!(asked.contains(&wanted), "{option}: {asked:?}");
        let other = dir.path().join(other);
        let refused = "VerificationKey_ed25519";
        refused_before_the_socket(
            "committee-state",
            &[option, other.to_str().unwrap()],
            refused,
        );
    }
    let cold = "cc_cold_vk1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsmzghlm";
    let hot = "cc_hot_vk1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsxgk3um";
    for (option, value, message) in [
        ("--cold-verification-key", cold, "takes a key in hex"),
        ("--hot-key", hot, "takes a key in hex"),
        ("--cold-verification-key-hash", "55", "28 bytes"),
        ("--hot-script-hash", "zz", "takes a hash in hex"),
    ] {
        refused_before_the_socket("committee-state", &[option, value], message);
    }
}

/// cardano-cli 11.7.0.0 `--output-text` writes the bytes of the state, whatever they hold.
/// It exits 1 if the node sends another byte after the reply (`UnexpectedIngress`).
#[test]
fn ledger_state_text_is_the_cbor_of_the_node() {
    let query = vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x81, 0x0c];
    for (reply, code, printed) in [
        (
            vec![0x82, 0x04, 0x81, 0x82, 0x01, 0x02],
            0,
            vec![0x82, 0x01, 0x02],
        ),
        (vec![0x82, 0x04, 0x81, 0x82, 0x01, 0x02, 0x00], 1, vec![]),
    ] {
        let script = Script(vec![
            (query_bytes("era"), tip_fixture("era")),
            (query.clone(), reply),
        ]);
        let (output, asked) = run(&["ledger-state", "--output-text"], script);
        assert_eq!(output.status.code(), Some(code), "{asked:?}");
        assert_eq!(output.stdout, printed);
    }
}

fn ledger_state(era: Vec<u8>, state: &[u8], args: &[&str]) -> std::process::Output {
    let query = vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x81, 0x0c];
    let reply = [&[0x82, 0x04, 0x81], state].concat();
    let script = Script(vec![(query_bytes("era"), era), (query, reply)]);
    run(&[&["ledger-state"], args].concat(), script).0
}

/// `fixtures/ledger_state`: what cardano-cli 12.0.0.0 printed for the state of a cardano-node, and
/// for one with parts made by hand. The state in the form of cardano-node 11.2, which it cannot
/// read, gives the same.
#[test]
fn ledger_state_prints_what_cardano_cli_prints() {
    let devnet: &[u8] = include_bytes!("fixtures/ledger_state/devnet.cbor");
    let hand: &[u8] = include_bytes!("fixtures/ledger_state/hand.cbor");
    // An anchor URL (twice), a relay's name and a metadata URL (of two pools each) hold U+009B.
    // cardano-cli prints it as it is in JSON, where a terminal takes it for an escape sequence.
    let hand_json = include_str!("fixtures/ledger_state/hand.json");
    assert_eq!(hand_json.matches('\u{9b}').count(), 6);
    let hand_json = &hand_json.replace('\u{9b}', "\\u009b");
    let devnet_json = include_str!("fixtures/ledger_state/devnet.json");
    for (state, args, printed) in [
        (devnet, &[][..], devnet_json),
        (
            include_bytes!("fixtures/ledger_state/devnet-11.cbor"),
            &[],
            devnet_json,
        ),
        (hand, &[], hand_json),
        (hand, &["--output-json"], hand_json),
        (
            hand,
            &["--output-yaml"],
            include_str!("fixtures/ledger_state/hand.yaml"),
        ),
    ] {
        let output = ledger_state(tip_fixture("era"), state, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        let stdout = stdout(&output);
        let raw = |c: char| c.is_control() && c != '\n';
        assert!(!stdout.contains(raw), "{args:?}: a control character");
        // All lines that differ, not only the first.
        let lines = stdout.lines().zip(printed.lines()).enumerate();
        let differ: Vec<_> = lines.filter(|(_, (ours, theirs))| ours != theirs).collect();
        assert!(
            differ.is_empty(),
            "{args:?}: ours, cardano-cli's: {differ:#?}"
        );
        assert!(stdout == printed, "{args:?}: not the same length");
    }
}

/// The state that a cardano-node 12.0.1 sent in Dijkstra, and what cardano-cli 12.0.0.0 printed at
/// the same point.
#[test]
fn ledger_state_reads_the_reply_of_cardano_node_12() {
    let state: &[u8] = include_bytes!("fixtures/cardano_node_12/ledger_state.cbor");
    let theirs = include_str!("fixtures/cardano_node_12/ledger_state.json");
    let bytes = |text: &str| hex::decode(text).unwrap();
    let script = Script(vec![
        (bytes("8203820082028101"), bytes("820407")),
        (
            bytes("8203820082008207810c"),
            [&[0x82, 0x04, 0x81], state].concat(),
        ),
    ]);
    let (output, asked) = run(&["ledger-state"], script);
    assert!(output.status.success(), "{asked:?}");
    assert!(stdout(&output) == theirs, "not what cardano-cli printed");
}

/// Nothing is printed for a state that cannot be read, and the error names the field. cardano-cli
/// prints the CBOR in an annotated form then.
#[test]
fn ledger_state_refuses_what_it_cannot_read() {
    let devnet: &[u8] = include_bytes!("fixtures/ledger_state/devnet.cbor");
    let refused = |era: Vec<u8>, state: &[u8], why: &str| {
        let output = ledger_state(era, state, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert_eq!(stdout(&output), "");
        assert!(stderr.contains(why), "{stderr}");
    };
    refused(
        tip_fixture("era"),
        &[0x82, 0x01, 0x02],
        "Cannot read the ledger state: NewEpochState: expected 7 fields",
    );
    // A DRep that is a number. The message is whole: of a part of one the client gives nothing to
    // the command.
    refused(
        tip_fixture("era"),
        &[
            0x87, 0x02, 0xa0, 0xa0, 0x84, 0x82, 0x00, 0x00, 0x82, 0x83, 0x83, 0xa1, 0x00, 0x00,
            0xa0, 0x00, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00, 0x00, 0x00,
        ],
        "stateBefore: esLState: delegationState: vstate: dreps:",
    );
    refused(
        tip_fixture("era"),
        &[devnet, &[0x00]].concat(),
        "the node sent more than its reply",
    );
    // The hash of an anchor is a byte short. The error does not quote the URL before it, which has
    // an escape sequence and a line break.
    let mut hand = include_bytes!("fixtures/ledger_state/hand.cbor").to_vec();
    let url_end = b"\x1b[31m\xc2\x9b2J\nlastEpoch: 9\x58\x20\xaa";
    let at = hand.windows(url_end.len()).position(|w| w == url_end);
    let hash = at.unwrap() + url_end.len() - 1;
    hand[hash - 1] = 31;
    hand.remove(hash);
    let output = ledger_state(tip_fixture("era"), &hand, &[]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let wanted = "Error: Cannot read the ledger state: stateBefore: esLState: delegationState: \
                  vstate: dreps: a hash of 31 bytes instead of 32\n--output-text writes its CBOR.\n";
    assert!(stderr.starts_with(wanted), "{stderr:?}");
    assert!(!stderr.contains("example.com"), "{stderr:?}");
    // Babbage, era 5.
    let mut babbage = tip_fixture("era");
    *babbage.last_mut().unwrap() = 5;
    refused(
        babbage,
        devnet,
        "This query is not supported in the era: Babbage",
    );
}

/// `fixtures/n2c_mempool_replies.json`: what cardano-cli 11.7.0.0 asks a node's mempool, and prints.
/// The ID of a transaction goes with its era.
#[test]
fn tx_mempool_prints_what_cardano_cli_prints() {
    let cases = include_str!("fixtures/n2c_mempool_replies.json");
    let cases: serde_json::Value = serde_json::from_str(cases).unwrap();
    let cases = cases.as_array().unwrap();
    assert_eq!(cases.len(), 10);
    for case in cases {
        let texts = |list: &serde_json::Value| -> Vec<String> {
            let texts = list.as_array().unwrap().iter();
            texts.map(|t| t.as_str().unwrap().to_string()).collect()
        };
        let mut script = vec![(query_bytes("era"), tip_fixture("era"))];
        let mut wanted = Vec::new();
        for exchange in case["exchanges"].as_array().unwrap() {
            let exchange = texts(exchange);
            wanted.push(format!("monitor {}", exchange[0]));
            let [ask, reply] = [0, 1].map(|i| hex::decode(&exchange[i]).unwrap());
            script.push((ask, reply));
        }
        let args = texts(&case["args"]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (output, asked) = run(&args, Script(script));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        assert!(asked.ends_with(&wanted), "{args:?}: {asked:?}");
        assert_eq!(
            stdout(&output),
            case["stdout"].as_str().unwrap(),
            "{args:?}"
        );
    }
}

/// A transaction ID belongs to `tx-exists`, and only to it.
#[test]
fn tx_mempool_refuses_a_wrong_command_line() {
    let id = "ab".repeat(32);
    let short = "ab".repeat(31);
    let exists = "tx-exists";
    for (args, message) in [
        (vec![exists], "tx-exists needs the ID"),
        (vec![exists, &short], "Invalid transaction ID"),
        (vec!["info", &id], "only tx-exists takes"),
        (vec!["size"], "invalid value 'size'"),
        (
            vec!["info", "--output-json", "--output-yaml"],
            "cannot be used with",
        ),
    ] {
        refused_before_the_socket("tx-mempool", &args, message);
    }
}

/// One kind of selection, and one output form. cardano-cli takes an index above 65535 and asks for
/// its remainder.
#[test]
fn utxo_refuses_a_wrong_command_line() {
    let address = "addr_test1vqg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygxrcya6";
    let tx_in = format!("{}#0", "01".repeat(32));
    let large = format!("{}#65536", "01".repeat(32));
    for (args, message) in [
        (vec![], "required arguments were not provided"),
        (
            vec!["--address", address, "--tx-in", &tx_in],
            "cannot be used with",
        ),
        (
            vec!["--address", address, "--whole-utxo"],
            "cannot be used with",
        ),
        (
            vec!["--whole-utxo", "--output-json", "--output-text"],
            "cannot be used with",
        ),
        (vec!["--tx-in", &large], "Invalid output index"),
    ] {
        refused_before_the_socket("utxo", &args, message);
    }
}

fn refused_before_the_socket(command: &str, args: &[&str], message: &str) {
    let output = Command::new(BIN)
        .args(["query", command, "--socket-path", "no-such-socket"])
        .args(["--testnet-magic", "1"])
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{command} {args:?}");
    assert!(stderr.contains(message), "{command} {args:?}: {stderr}");
}

/// The cases hold what cardano-cli 11.7.0.0 (`latest query ..`) printed for a reply, or `null`
/// where it printed nothing and exited 1, and dugite-cli must do the same. Returns how many
/// were printed and how many refused.
fn prints_what_cardano_cli_prints(cases: &str) -> (u32, u32) {
    let cases: serde_json::Value = serde_json::from_str(cases).unwrap();
    let bytes = |value: &serde_json::Value| hex::decode(value.as_str().unwrap()).unwrap();
    let (mut printed, mut refused) = (0, 0);
    // The newer files name the cardano-cli beside the cases.
    let cases = cases.get("cases").unwrap_or(&cases);
    for case in cases.as_array().unwrap() {
        let args: Vec<&str> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        // Conway, unless the case names the era of the node.
        let era = match case["era"].as_u64() {
            Some(era) => vec![0x82, 0x04, u8::try_from(era).unwrap()],
            None => tip_fixture("era"),
        };
        let mut script = vec![
            (query_bytes("era"), era),
            (bytes(&case["query"]), bytes(&case["reply"])),
        ];
        for next in case["then"].as_array().into_iter().flatten() {
            script.push((bytes(&next["query"]), bytes(&next["reply"])));
        }
        let sent = |(query, _): &Exchange| format!("query {}", hex::encode(query));
        let sent: Vec<String> = script[1..].iter().map(sent).collect();
        let (output, asked) = run(&args, Script(script));
        let stderr = String::from_utf8_lossy(&output.stderr);
        for sent in sent {
            assert!(asked.contains(&sent), "{args:?}: {asked:?} {stderr}");
        }
        match case["stdout"].as_str() {
            Some(expected) => {
                assert!(output.status.success(), "{case}: {stderr}");
                // cardano-cli writes no line end here; ours of `treasury` stays.
                let ours = stdout(&output);
                if ours.strip_suffix('\n') != Some(expected) {
                    assert_eq!(ours, expected, "{case}");
                }
                printed += 1;
            }
            None => {
                assert_eq!(output.status.code(), Some(1), "{case}");
                assert_eq!(stdout(&output), "", "{case}");
                refused += 1;
            }
        }
    }
    (printed, refused)
}

/// `golden/cli-12.0/bls/online-*`: what cardano-cli 12.0.0.0 wrote with the parameters of a pool of
/// `fixtures/n2c_pool_state_12.json`. It refuses the state of a node that is in another era.
#[test]
fn a_bls_key_is_registered_with_the_parameters_that_the_node_has() {
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/cli-12.0");
    let cases = include_str!("fixtures/n2c_pool_state_12.json");
    let cases: serde_json::Value = serde_json::from_str(cases).unwrap();
    let pool = "44".repeat(28);
    let with_key = |case: &&serde_json::Value| {
        let printed = case["stdout"].as_str().unwrap_or_default();
        case["era"] == 7 && printed.contains("blsPossessionProof") && printed.starts_with('{')
    };
    let reply = cases["cases"].as_array().unwrap().iter().find(with_key);
    let reply = hex::decode(reply.unwrap()["reply"].as_str().unwrap()).unwrap();
    let none = vec![0x82, 0x04, 0x81, 0xa0];
    for (name, option, era, reply) in [
        ("online-current", "--current-params", 7, &reply),
        ("online-pending", "--pending-params", 7, &reply),
        ("online-no-pool", "--current-params", 7, &none),
        ("in Conway", "--current-params", 6, &reply),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let args = [
            "dijkstra",
            "stake-pool",
            "bls-registration-certificate",
            "online",
            "--stake-pool-id",
            &pool,
            option,
            "--bls-signing-key-file",
            "keys/bls2.skey",
            "--out-file",
            out.to_str().unwrap(),
        ];
        let query = format!("820382008200820{era}83182881d9010281581c{pool}f4");
        let script = Script(vec![
            (query_bytes("era"), vec![0x82, 0x04, era]),
            (hex::decode(query).unwrap(), reply.clone()),
        ]);
        let (output, asked) = run_in(&golden, &args, script);
        let stderr = String::from_utf8(output.stderr).unwrap();
        let expected = |suffix| std::fs::read(golden.join(format!("bls/{name}.{suffix}")));
        if let Ok(certificate) = expected("cert") {
            assert!(output.status.success(), "{name}: {asked:?} {stderr}");
            assert_eq!(std::fs::read(&out).unwrap(), certificate, "{name}");
            assert_eq!(stderr.as_bytes(), expected("stderr").unwrap(), "{name}");
        } else {
            assert_eq!(output.status.code(), Some(1), "{name}");
            assert!(!out.exists(), "{name}");
            let error = match expected("stderr") {
                Ok(text) => String::from_utf8(text)
                    .unwrap()
                    .lines()
                    .nth(1)
                    .unwrap()
                    .into(),
                Err(_) => "Current ledger era: Conway".to_string(),
            };
            assert!(stderr.contains(&error), "{name}: {stderr}");
        }
    }
}

/// cardano-cli 11.7.0.0 refuses each of these command lines, before it opens the socket: it
/// needs `--all-stake-pools` or an id, and an id has the prefix `pool` or is hex.
#[test]
fn pool_queries_without_a_valid_pool_selection_are_refused() {
    let drep = "drep1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zkqglyq";
    let part = "11".repeat(5);
    let pool = "11".repeat(28);
    let id = "--stake-pool-id";
    for command in ["pool-params", "pool-state", "stake-snapshot"] {
        for args in [
            vec![],
            vec![id, drep],
            vec![id, &part],
            vec!["--all-stake-pools", id, &pool],
        ] {
            let output = Command::new(BIN)
                .args(["query", command, "--socket-path", "no-such-socket"])
                .args(["--testnet-magic", "1"])
                .args(&args)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(!output.status.success(), "{command} {args:?}");
            assert!(
                stderr.contains("stake-pool"),
                "{command} {args:?}: {stderr}"
            );
            assert_eq!(stdout(&output), "", "{command} {args:?}");
        }
    }
}

/// `kes-period-info` and `protocol-state` against hand-made node states. The certificates, the
/// states and the expected output are not dugite's: `cardano_cli_11.json` holds what cardano-cli
/// 11.7.0.0 printed for the same replies (`fixtures/README.md` says how it was made).
#[test]
fn kes_period_info_and_protocol_state_print_what_cardano_cli_prints() {
    let golden: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/kes_period_info/cardano_cli_11.json")).unwrap();
    let mut names = Vec::new();
    for case in golden["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut replies = golden["replies"].as_object().unwrap().clone();
        if let Some(own) = case["replies"].as_object() {
            replies.extend(own.clone());
        }
        let script = Script(
            replies
                .iter()
                .map(|(query, reply)| {
                    let reply = hex::decode(reply.as_str().unwrap()).unwrap();
                    (hex::decode(query).unwrap(), reply)
                })
                .collect(),
        );
        let mut args = vec![case["command"].as_str().unwrap()];
        if let Some(cert) = case.get("cert") {
            std::fs::write(dir.path().join("node.cert"), cert.to_string()).unwrap();
            args.extend(["--op-cert-file", "node.cert"]);
        }
        args.extend(
            case["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap()),
        );

        // A certificate that does not decode is refused before the node is asked.
        let (output, asked) = if case["asks_the_node"] == true {
            run_in(dir.path(), &args, script)
        } else {
            let mut command = Command::new(BIN);
            command.current_dir(dir.path()).arg("query").args(&args);
            command.args(["--socket-path", "no-node", "--testnet-magic", "1"]);
            (command.output().unwrap(), Vec::new())
        };
        assert_eq!(
            output.status.code().map(i64::from),
            case["exit"].as_i64(),
            "{name}: {} {asked:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            case["stdout"].as_str().unwrap(),
            "{name}"
        );
        if let Some(file) = case["out_file"].as_str() {
            let written = std::fs::read_to_string(dir.path().join("out.json")).unwrap();
            assert_eq!(written, file, "{name}");
        }
        if let Some(error) = case["error"].as_str() {
            // The text of a CBOR error is the library's own; what comes before it is not.
            let error = error.split(" DecoderError").next().unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains(error), "{name}: {stderr}");
        }
        names.push(name.to_string());
    }
    // Every case of the fixture ran; the ones #1992 names are among them.
    assert_eq!(names.len(), 41);
    for wanted in [
        "valid",
        "last_period",
        "just_expired",
        "not_yet_valid",
        "counter_too_low",
        "counter_one_higher",
        "counter_two_higher",
        "no_blocks_yet",
        "state_json",
    ] {
        assert!(names.iter().any(|n| n == wanted), "{wanted}");
    }
}

/// `protocol-state` in Dijkstra: a reply of cardano-node 12.0.1, and what cardano-cli 12.0.0.0
/// printed at the same point.
#[test]
fn protocol_state_reads_the_reply_of_cardano_node_12() {
    let recorded: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/cardano_node_12/protocol_state.json")).unwrap();
    let bytes = |text: &str| hex::decode(text).unwrap();
    let script = Script(vec![
        (bytes("8203820082028101"), bytes("820407")),
        (
            bytes("8203820082008207810d"),
            bytes(recorded["dijkstra"].as_str().unwrap()),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let (output, asked) = run_in(dir.path(), &["protocol-state"], script);
    assert!(output.status.success(), "{asked:?} {output:?}");
    let printed = String::from_utf8(output.stdout).unwrap();
    let theirs = recorded["dijkstra_printed"].as_str().unwrap();
    assert_eq!(printed.trim_end(), theirs.trim_end());
}

/// `stake-address-info`: what cardano-cli 11.7.0.0 printed for hand-made node replies, for a key
/// and for a script address. The replies are keyed by the queries cardano-cli sent, without its
/// `GetCBOR` wrapper, so a query for the wrong credential type gets no answer.
#[test]
fn stake_address_info_prints_what_cardano_cli_prints() {
    let golden: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/stake_address_info/cardano_cli_11.json"
    ))
    .unwrap();
    let mut answered = 0;
    let mut refused = 0;
    for case in golden["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut args = vec![
            "stake-address-info",
            "--address",
            case["address"].as_str().unwrap(),
        ];
        args.extend(
            case["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap()),
        );
        // An address is refused before the node is asked: there is none.
        if let Some(error) = case["error"].as_str() {
            let mut command = Command::new(BIN);
            command.current_dir(dir.path()).arg("query").args(&args);
            command.args(["--socket-path", "no-node", "--testnet-magic", "1"]);
            let output = command.output().unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(output.status.code(), Some(1), "{name}: {stderr}");
            assert!(output.stdout.is_empty(), "{name}");
            // The second line names cardano-cli's own options.
            let error = error.lines().next().unwrap();
            assert!(stderr.contains(error), "{name}: {stderr}");
            refused += 1;
            continue;
        }
        let script = Script(
            case["replies"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(query, reply)| {
                    let reply = hex::decode(reply.as_str().unwrap()).unwrap();
                    (hex::decode(query).unwrap(), reply)
                })
                .collect(),
        );
        let (output, asked) = run_in(dir.path(), &args, script);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{name}: {stderr} {asked:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            case["stdout"].as_str().unwrap(),
            "{name}"
        );
        if let Some(file) = case["out_file"].as_str() {
            let written = std::fs::read_to_string(dir.path().join("out.json")).unwrap();
            assert_eq!(written, file, "{name}");
        }
        answered += 1;
    }
    assert_eq!((answered, refused), (26, 10));
}

/// cardano-ledger 8af7a3a915's goldens for `queryCommitteeMembersState`: the
/// node's reply bytes (two values in one list) and, dedented, the JSON of each.
/// The second holds every status, hot credential state and next epoch change,
/// resignations with and without an anchor included.
#[test]
fn committee_state_prints_the_haskell_golden_json() {
    let cbor = fixture("n2c_committee_state", "golden", "cbor");
    // `82 <empty state: 4 bytes> <full state>`.
    for (state, want) in [
        (
            &cbor[1..5],
            include_str!("fixtures/n2c_committee_state/golden/empty.json"),
        ),
        (
            &cbor[5..],
            include_str!("fixtures/n2c_committee_state/golden/members.json"),
        ),
    ] {
        let mut reply = vec![0x82, 0x04, 0x81];
        reply.extend_from_slice(state);
        let script = Script(vec![
            (query_bytes("era"), tip_fixture("era")),
            (query_bytes("committee_state"), reply),
        ]);
        let (output, asked) = run(&["committee-state"], script);
        assert!(
            output.status.success(),
            "{}; asked {asked:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_answered("committee-state", &asked, "committee_state");
        assert_eq!(stdout(&output), want.trim_end_matches('\n'));
    }
}

/// The magic of the handshake doesn't tell `--mainnet` from `--testnet-magic 764824073`:
/// cardano-cli 11.7.0.0 asks the node for its Shelley genesis and exits 1 if the network differs.
/// It asks nothing of a node in Byron.
#[test]
fn a_query_refuses_a_node_of_the_other_network() {
    const MAINNET_MAGIC: u64 = 764_824_073;
    let genesis_query = vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x81, 0x0b];
    // `[4, [[systemStart, 764824073, network id, 12 more fields]]]`
    let genesis = |network_id: u8| {
        let mut reply = vec![0x82, 0x04, 0x81, 0x8f, 0x83, 0x19, 0x07, 0xe1, 0x01, 0x00];
        reply.extend([0x1a, 0x2d, 0x96, 0x4a, 0x09, network_id]);
        reply.extend([0x00; 12]);
        reply
    };
    let mainnet = &["--mainnet"][..];
    let testnet = &["--testnet-magic", "764824073"][..];
    let cases = [
        (mainnet, 6, 1, None),
        (testnet, 6, 0, None),
        (
            testnet,
            6,
            1,
            Some("a testnet with network magic 764824073, but the node is on mainnet."),
        ),
        (
            mainnet,
            6,
            0,
            Some("mainnet, but the node is on a testnet with network magic 764824073."),
        ),
        (testnet, 0, 1, None),
    ];
    let commands = [&["era-history"][..], &["tx-mempool", "info"]];
    for ((network, era, network_id, refusal), command) in cases
        .into_iter()
        .flat_map(|case| commands.map(|command| (case, command)))
    {
        let script = Script(vec![
            (query_bytes("era"), vec![0x82, 0x04, era]),
            (genesis_query.clone(), genesis(network_id)),
            (query_bytes("history"), tip_fixture("history")),
            // `MsgAcquire`, and `MsgGetSizes`
            (vec![0x81, 0x01], vec![0x82, 0x02, 0x05]),
            (vec![0x81, 0x09], vec![0x82, 0x0a, 0x83, 0x03, 0x02, 0x01]),
        ]);
        let args = [command, network].concat();
        let (output, asked) = run_on(MAINNET_MAGIC, Path::new("."), &args, script);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let case = format!("{args:?}, era {era}, id {network_id}: {stderr} ({asked:?})");
        match refusal {
            None => assert!(output.status.success(), "{case}"),
            Some(text) => {
                assert_eq!(output.status.code(), Some(1), "{case}");
                assert_eq!(stdout(&output), "", "{case}");
                assert!(stderr.contains(text), "{case}");
            }
        }
        let genesis_asked = asked.contains(&format!("query {}", hex::encode(&genesis_query)));
        assert_eq!(genesis_asked, era != 0, "{case}");
    }
}
