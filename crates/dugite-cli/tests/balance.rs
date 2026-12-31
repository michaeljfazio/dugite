//! `transaction build` without `--fee` against cardano-cli 11.7.0.0:
//! `fixtures/balance/cardano-cli-11.7.json`. The real cardano-cli built these transactions with the
//! replies that the mock node here gives: the same outputs, pools and deposits, and the protocol
//! parameters of `n2c_pparams_replies/conway.hex`. And `dijkstra transaction build` against
//! cardano-cli 12.0.0.0: `fixtures/dijkstra_transaction/cardano-cli-12.json`.

use dugite_network::protocol;
use dugite_network::protocol::local_state_query::{
    TAG_ACQUIRED, TAG_ACQUIRE_IMMUTABLE, TAG_ACQUIRE_SPECIFIC, TAG_ACQUIRE_VOLATILE, TAG_DONE,
    TAG_QUERY, TAG_RELEASE,
};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const MAGIC: u64 = 1;
/// `[3, [0, [0, [6, ..`: a query of the Conway era. The query follows, `[tag, ..]`.
const CONWAY_QUERY: [u8; 8] = [0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06];
const DIJKSTRA_QUERY: [u8; 8] = [0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x07];
const CURRENT_ERA: [u8; 8] = [0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x01];

/// The transaction of an output at a Byron address, which is not in the recording.
const BYRON_INPUT: &str = "acacacacacacacacacacacacacacacacacacacacacacacacacacacacacacacac";

struct Node {
    era: u8,
    /// How the queries start that the recorded answers are for
    query: [u8; 8],
    magic: u64,
    mainnet: bool,
    parameters: Vec<u8>,
    /// Transaction input and output
    utxo: Vec<(Vec<u8>, Vec<u8>)>,
    pools: Vec<Vec<u8>>,
    /// Credential and lovelace
    deposits: Vec<(Vec<u8>, Vec<u8>)>,
    /// Every query that arrived, answered or not
    asked: Mutex<Vec<Vec<u8>>>,
}

fn number(n: u64) -> Vec<u8> {
    let mut cbor = Vec::new();
    minicbor::Encoder::new(&mut cbor).u64(n).unwrap();
    cbor
}

impl Node {
    fn new(recorded: &Value) -> Self {
        let bytes = |value: &Value| hex::decode(value.as_str().unwrap()).unwrap();
        let path = "tests/fixtures/n2c_pparams_replies/conway.hex";
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        let byron = [
            &[0x82, 0x58, 0x20][..],
            &hex::decode(BYRON_INPUT).unwrap(),
            &[0x00],
        ]
        .concat();
        // `[address, 20 ada]`
        let byron_output = hex::decode(concat!(
            "82582b82d818582183581c22222222222222222222222222222222222222222222222222222222a0001a25",
            "664a0a1a01312d00"
        ))
        .unwrap();
        let utxo = recorded["utxo"].as_array().unwrap().iter().map(|entry| {
            let (id, index) = entry["input"].as_str().unwrap().split_once('#').unwrap();
            let index = number(index.parse().unwrap());
            let input = [&[0x82, 0x58, 0x20][..], &hex::decode(id).unwrap(), &index].concat();
            (input, bytes(&entry["output"]))
        });
        let deposits = recorded["deposits"].as_object().into_iter().flatten();
        let deposits = deposits.map(|(key, deposit)| {
            let key = hex::decode(key).unwrap();
            let credential = [&[0x82, 0x00, 0x58, 0x1c][..], &key].concat();
            (credential, number(deposit.as_u64().unwrap()))
        });
        Self {
            era: 6,
            query: CONWAY_QUERY,
            magic: MAGIC,
            mainnet: false,
            parameters: match recorded.get("parameters") {
                Some(reply) => bytes(reply),
                None => hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap(),
            },
            utxo: utxo.chain([(byron, byron_output)]).collect(),
            pools: recorded["pools"]
                .as_array()
                .unwrap()
                .iter()
                .map(bytes)
                .collect(),
            deposits: deposits.collect(),
            asked: Mutex::default(),
        }
    }

    /// The reply to `query`, a `MsgResult`. A map has the entries whose keys the query names.
    fn answer(&self, query: &[u8]) -> Vec<u8> {
        if query == CURRENT_ERA {
            return vec![0x82, 0x04, self.era];
        }
        let query = query
            .strip_prefix(&self.query[..])
            .expect("a query of the node's era");
        let map = |entries: &[(Vec<u8>, Vec<u8>)]| {
            let asked = |key: &[u8]| query.windows(key.len()).any(|part| part == key);
            let found: Vec<_> = entries.iter().filter(|(key, _)| asked(key)).collect();
            assert!(found.len() < 24);
            let mut cbor = vec![0x82, 0x04, 0x81, 0xa0 + found.len() as u8];
            for (key, value) in found {
                cbor.extend([&key[..], value].concat());
            }
            cbor
        };
        match query {
            [0x81, 0x03] => self.parameters.clone(),
            // The Shelley genesis: the start, the magic, the network id and 12 more fields
            [0x81, 0x0b] => {
                let start = [0x82, 0x04, 0x81, 0x8f, 0x83, 0x19, 0x07, 0xe1, 0x01, 0x00];
                let network = [u8::from(self.mainnet)];
                [&start[..], &number(self.magic), &network, &[0; 12]].concat()
            }
            [0x82, 0x06 | 0x0f, ..] => map(&self.utxo),
            [0x81, 0x10] => {
                let mut cbor = vec![0x82, 0x04, 0x81, 0xd9, 0x01, 0x02];
                // `Set` through cardano-binary: a length, however many there are
                minicbor::Encoder::new(&mut cbor)
                    .array(self.pools.len() as u64)
                    .unwrap();
                for pool in &self.pools {
                    cbor.extend([&[0x58, 0x1c][..], pool].concat());
                }
                cbor
            }
            [0x82, 0x16, ..] => map(&self.deposits),
            other => panic!("unexpected query {}", hex::encode(other)),
        }
    }

    async fn serve(self: Arc<Self>, stream: tokio::net::UnixStream) {
        let direction = dugite_network::Direction::ResponderDir;
        let mut mux = dugite_network::Mux::new(dugite_network::UnixBearer::new(stream), false);
        let mut handshake = mux.subscribe(protocol::PROTOCOL_HANDSHAKE, direction, 65536);
        let mut queries = mux.subscribe(protocol::PROTOCOL_N2C_STATEQUERY, direction, 1_048_576);
        let mux = tokio::spawn(async move { mux.run().await });
        let version = dugite_network::N2CVersionData::new(self.magic);
        dugite_network::handshake::run_n2c_handshake_server(&mut handshake, &version)
            .await
            .unwrap();
        while let Ok(message) = queries.recv().await {
            let mut d = minicbor::Decoder::new(&message);
            d.array().unwrap();
            match d.u64().unwrap() {
                TAG_ACQUIRE_SPECIFIC | TAG_ACQUIRE_VOLATILE | TAG_ACQUIRE_IMMUTABLE => {
                    let acquired = [&[0x81][..], &number(TAG_ACQUIRED)].concat();
                    queries.send(acquired).await.unwrap();
                }
                TAG_QUERY => {
                    self.asked.lock().unwrap().push(message.to_vec());
                    // Only a node of that era has the recorded answers. Another one hangs up, so
                    // that a client that asks it anyway fails instead of waiting.
                    if self.era != self.query[7] && message[..] != CURRENT_ERA {
                        break;
                    }
                    queries.send(self.answer(&message)).await.unwrap()
                }
                TAG_RELEASE => {}
                TAG_DONE => break,
                other => panic!("unexpected message {other}"),
            }
        }
        mux.abort();
    }
}

struct Setup {
    dir: tempfile::TempDir,
    magic: String,
    recorded: Value,
    node: Arc<Node>,
    _runtime: tokio::runtime::Runtime,
}

impl Setup {
    /// A node of the hard-fork era `era`, and a folder with its socket and the recorded files.
    fn new(era: u8) -> Self {
        Self::with(|node| node.era = era)
    }

    fn with(change: impl FnOnce(&mut Node)) -> Self {
        let text = include_str!("fixtures/balance/cardano-cli-11.7.json");
        Self::recorded(text, change)
    }

    fn recorded(text: &str, change: impl FnOnce(&mut Node)) -> Self {
        let recorded: Value = serde_json::from_str(text).unwrap();
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in recorded["files"].as_object().unwrap() {
            std::fs::write(dir.path().join(name), content.to_string()).unwrap();
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let socket = dir.path().join("socket");
        let listener = runtime.block_on(async { tokio::net::UnixListener::bind(socket).unwrap() });
        let mut node = Node::new(&recorded);
        change(&mut node);
        let magic = node.magic.to_string();
        let node = Arc::new(node);
        let server = node.clone();
        runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(server.clone().serve(stream));
            }
        });
        Self {
            dir,
            magic,
            recorded,
            node,
            _runtime: runtime,
        }
    }

    fn case(&self, name: &str) -> Vec<String> {
        let cases = self.recorded["cases"].as_array().unwrap();
        let case = cases.iter().find(|case| case["name"] == name).unwrap();
        arguments(case)
    }

    /// The body that `transaction build` wrote, and what it printed; or the error.
    fn build(&self, args: &[String]) -> Result<(String, String), String> {
        let change = self.recorded["change_address"].as_str().unwrap();
        let change = ["--change-address", change].map(str::to_string);
        self.build_without_change(&[&change[..], args].concat())
    }

    fn build_without_change(&self, args: &[String]) -> Result<(String, String), String> {
        let out = self.dir.path().join("out");
        let _ = std::fs::remove_file(&out);
        let Output {
            status,
            stdout,
            stderr,
        } = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
            .args(["transaction", "build", "--testnet-magic", &self.magic])
            .args(["--socket-path", "socket", "--out-file", "out"])
            .args(args)
            .current_dir(self.dir.path())
            .output()
            .unwrap();
        if !status.success() {
            assert!(!out.exists(), "{args:?}");
            return Err(String::from_utf8(stderr).unwrap());
        }
        let file: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        // `[body, witnesses, valid, ..]`
        let tx = hex::decode(file["cborHex"].as_str().unwrap()).unwrap();
        let mut decoder = minicbor::Decoder::new(&tx);
        assert_eq!(decoder.array().unwrap(), Some(4));
        decoder.skip().unwrap();
        let body = hex::encode(&tx[1..decoder.position()]);
        // The fee is on stderr, as in cardano-cli 12.
        assert!(stdout.is_empty(), "{args:?}");
        Ok((body, String::from_utf8(stderr).unwrap()))
    }
}

fn arguments(case: &Value) -> Vec<String> {
    let args = case["args"].as_array().unwrap().iter();
    args.map(|arg| arg.as_str().unwrap().to_string()).collect()
}

#[test]
fn the_balanced_transaction_is_that_of_cardano_cli() {
    let setup = Setup::new(6);
    let cases = setup.recorded["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 68);
    let mut wrong = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        match (setup.build(&arguments(case)), case["body"].as_str()) {
            (Ok((body, _)), Some(expected)) if body == expected => {}
            (Err(error), None) => {
                // For the reason that cardano-cli has, not for another one.
                let reason = match name {
                    "tokens-too-many" | "one-too-few" | "too-few" => "is negative",
                    "one-lovelace-left" | "change-too-small" => "a change output needs at least",
                    "output-too-small" => "needs at least",
                    "unknown-input" | "only-unknown" | "unknown-reference-input" => {
                        "not in the UTxO"
                    }
                    "collateral-without-script" => "collateral inputs, but no Plutus script",
                    other => panic!("no reason for {other}"),
                };
                if !error.contains(reason) {
                    wrong.push(format!("{name}: {error}"));
                }
            }
            (ours, theirs) => wrong.push(format!("{name}: {ours:?}\n  not {theirs:?}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_fee_is_printed() {
    let setup = Setup::new(6);
    let (_, printed) = setup.build(&setup.case("payment")).unwrap();
    let line = "Estimated transaction fee: 170077 Lovelace\n";
    assert!(printed.starts_with(line), "{printed}");
}

/// With `--fee` the node is asked only for the cost models. cardano-cli 11.7.0.0 computed the
/// hashes from the same parameters in a file, which `tx_set_encoding_parity.rs` also compares.
#[test]
fn the_cost_models_of_the_node_are_in_the_script_integrity_hash() {
    let setup = Setup::new(6);
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/tx-set-encoding");
    let file = |name: &str| golden.join(name).display().to_string();
    let payment = setup.case("payment");
    let output = payment.iter().position(|arg| arg == "--tx-out").unwrap();
    for (script, expected) in [
        (
            "s1.plutus",
            "5a474ab536df7cd041a8c0cf9a1da13cf8a385c33deac202639fa7d548d714dd",
        ),
        (
            "s2.plutus",
            "2f1b5abfd7165a6c5baeee8566d2d01788cacfcfb8455da7c78d34d0c77b4ef6",
        ),
        (
            "s3.plutus",
            "77ffa7333fb3b22f1324c2807692bf164569da945a5d2216152158a299200975",
        ),
    ] {
        let args = [
            ["--tx-in", &format!("{}#0", "05".repeat(32))],
            ["--tx-in-script-file", &file(script)],
            ["--tx-in-datum-file", &file("d1.json")],
            ["--tx-in-redeemer-file", &file("r1.json")],
            // cardano-cli's `(steps,mem)` (100,200), as dugite-cli's `mem,steps`.
            ["--tx-in-execution-units", "200,100"],
            ["--tx-in-collateral", &format!("{}#0", "09".repeat(32))],
            ["--tx-out", &payment[output + 1]],
            ["--fee", "200000"],
        ];
        let args = args.concat().into_iter().map(str::to_string);
        let (body, _) = setup
            .build_without_change(&args.collect::<Vec<_>>())
            .unwrap();
        assert!(
            body.contains(&format!("0b5820{expected}")),
            "{script}: {body}"
        );
    }
}

/// The magic of the handshake doesn't tell mainnet from a testnet with its magic. cardano-cli 11.7
/// asks the node for its genesis and refuses.
#[test]
fn a_node_of_the_other_network_is_refused() {
    for mainnet in [false, true] {
        let setup = Setup::with(|node| {
            node.magic = 764_824_073;
            node.mainnet = mainnet;
        });
        let built = setup.build(&setup.case("payment"));
        match mainnet {
            false => assert!(built.is_ok(), "{built:?}"),
            true => {
                let error = built.unwrap_err();
                assert!(error.contains("the node is on mainnet"), "{error}");
            }
        }
    }
}

/// Its cost or its signers would be missing in the fee.
#[test]
fn what_is_not_supported_is_refused() {
    let setup = Setup::new(6);
    let file = |name: &str, kind: &str, cbor: String| {
        let file = serde_json::json!({"type": kind, "description": "", "cborHex": cbor});
        std::fs::write(setup.dir.path().join(name), file.to_string()).unwrap();
    };
    let (hash, transaction_id) = ("41".repeat(28), "77".repeat(32));
    // Registration, with a deposit, of the stake credential `[kind, hash]`
    let certificate = |kind: u8| format!("830782{kind:02x}581c{hash}1a001e8480");
    file("key-cert", "CertificateConway", certificate(0));
    file("script-cert", "CertificateConway", certificate(1));
    let votes = |voter: u8| format!("a182{voter:02x}581c{hash}a1825820{transaction_id}008201f6");
    for (name, voter) in [
        ("key-votes", 2),
        ("script-votes", 3),
        ("committee-votes", 1),
    ] {
        file(name, "Governance voting procedures", votes(voter));
    }
    // One lovelace from the treasury, with the hash of the guardrails script
    let account = format!("581de0{}", "31".repeat(28));
    let action = format!("8302a1{account}01581c{hash}");
    let anchor = format!("8261615820{transaction_id}");
    let proposal = format!("841b000000174876e800{account}{action}{anchor}");
    file("guardrails", "Governance proposal", proposal);
    file("plutus", "PlutusScriptV3", "46450101002499".into());
    std::fs::write(setup.dir.path().join("data"), r#"{"int": 42}"#).unwrap();
    let parameters = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/tx-set-encoding/pp.json"
    );

    let withdrawal = |header: u8| {
        let hrp = bech32::Hrp::parse("stake_test").unwrap();
        let address = [&[header][..], &[0x31; 28]].concat();
        let address = bech32::encode::<bech32::Bech32>(hrp, &address).unwrap();
        format!("{address}+5")
    };
    let (by_key, by_script) = (withdrawal(0xe0), withdrawal(0xf0));
    let policy = "683ee13cb3a8af3b0199d9558494680ad5c2f56e67a13c1c9e0d583f";
    let mint = format!("1 {policy}.41");
    let script = format!(r#"{{"type": "sig", "keyHash": "{}"}}"#, "42".repeat(28));
    std::fs::write(setup.dir.path().join("policy"), script).unwrap();
    let script_input = format!("{}#0", "a8".repeat(32));
    let byron_input = format!("{BYRON_INPUT}#0");
    let payment = setup.case("payment");
    let with = |more: &[&str]| {
        let more: Vec<String> = more.iter().map(|arg| arg.to_string()).collect();
        setup.build(&[&payment[..], &more].concat())
    };
    // The same with a key works.
    with(&["--withdrawal", &by_key]).unwrap();
    with(&["--certificate-file", "key-cert"]).unwrap();
    with(&["--vote-file", "key-votes"]).unwrap();
    // The payment's last option is an output, so the script belongs to its only input.
    let plutus = [
        "--tx-in-script-file",
        "plutus",
        "--tx-in-datum-file",
        "data",
        "--tx-in-redeemer-file",
        "data",
        "--tx-in-execution-units",
        "(1,1)",
        "--protocol-params-file",
        parameters,
    ];
    let refused: [(&[&str], &str); 9] = [
        (&["--withdrawal", &by_script], "a withdrawal needs a script"),
        (
            &["--certificate-file", "script-cert"],
            "a certificate needs a script",
        ),
        (&["--vote-file", "script-votes"], "a vote needs a script"),
        (&["--vote-file", "committee-votes"], "a vote needs a script"),
        (
            &["--proposal-file", "guardrails"],
            "a proposal with a guardrails script",
        ),
        (
            &["--mint", &mint, "--mint-script-file", "policy"],
            "is not supported yet when `build` calculates",
        ),
        (&["--tx-in", &script_input], "needs a script"),
        (&["--tx-in", &byron_input], "is at a Byron address"),
        (&plutus, "is not supported yet when `build` calculates"),
    ];
    for (more, reason) in refused {
        let error = with(more).unwrap_err();
        assert!(error.contains(reason), "{more:?}: {error}");
        assert!(error.contains("--fee"), "{more:?}: {error}");
        if reason == "is not supported yet when `build` calculates" {
            for option in ["--tx-total-collateral", "--tx-out-return-collateral"] {
                assert!(error.contains(option), "{more:?}: {error}");
            }
        }
    }
}

/// `build` reads the outputs with the decoder of Conway, which is right only because it asks a
/// node of another era for nothing but the era.
#[test]
fn a_node_of_another_era_is_refused_and_asked_for_no_outputs() {
    for era in [0, 1, 5, 7, 8] {
        let setup = Setup::new(era);
        let error = setup.build(&setup.case("payment")).unwrap_err();
        let expected = format!("the node is in era {era}");
        assert!(error.contains(&expected), "{era}: {error}");
        let asked = setup.node.asked.lock().unwrap().clone();
        assert_eq!(asked, [CURRENT_ERA.to_vec()], "{era}");
    }
    // The outputs are among the questions that the mock node records.
    let setup = Setup::new(6);
    setup.build(&setup.case("payment")).unwrap();
    let asked = setup.node.asked.lock().unwrap().clone();
    let outputs = [&CONWAY_QUERY[..], &[0x82, 0x0f]].concat();
    assert!(
        asked.iter().any(|query| query.starts_with(&outputs)),
        "{asked:?}"
    );
}

/// Nothing was paid to it, and nothing said so.
#[test]
fn a_change_address_with_a_fee_is_refused() {
    let setup = Setup::new(6);
    let args = [&setup.case("payment")[..], &["--fee".into(), "5".into()]].concat();
    let error = setup.build(&args).unwrap_err();
    assert!(error.contains("--change-address"), "{error}");
}

/// The fee pays for the sub-transactions too, and the balance is that of all of them.
#[test]
fn the_balanced_dijkstra_transaction_is_that_of_cardano_cli() {
    let text = include_str!("fixtures/dijkstra_transaction/cardano-cli-12.json");
    let setup = Setup::recorded(text, |node| {
        node.era = 7;
        node.query = DIJKSTRA_QUERY;
        node.magic = 42;
    });
    let cases = setup.recorded["cases"].as_array().unwrap().iter();
    let cases: Vec<_> = cases.filter(|case| case["args"][0] == "build").collect();
    assert_eq!(cases.len(), 10);
    for case in cases {
        let out = setup.dir.path().join("out");
        let _ = std::fs::remove_file(&out);
        let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
            .args(["dijkstra", "transaction"])
            .args(arguments(case))
            .args(["--testnet-magic", "42", "--socket-path", "socket"])
            .args(["--out-file", "out"])
            .current_dir(setup.dir.path())
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        if case["file"].is_null() {
            assert!(!out.exists(), "{}", case["name"]);
            assert!(error.contains("is spent twice"), "{error}");
        } else {
            assert!(output.status.success(), "{}: {error}", case["name"]);
            // The keys in this order, with four spaces: every byte of cardano-cli's file.
            let part = |key: &str| format!("    \"{key}\": {}", case["file"][key]);
            let parts = ["type", "description", "cborHex"].map(part).join(",\n");
            let file = std::fs::read_to_string(&out).unwrap();
            assert_eq!(file, format!("{{\n{parts}\n}}\n"), "{}", case["name"]);
            // As in cardano-cli nothing is on stdout.
            assert!(output.stdout.is_empty(), "{}", case["name"]);
            // Of the two sub-transactions only the one that lacks 12000000 lovelace is named.
            let warnings: Vec<_> = error.lines().filter(|l| l.contains("pays for")).collect();
            if case["name"] == "build_short" {
                let [warning] = warnings[..] else {
                    panic!("{error}");
                };
                let sub = setup.recorded["files"]["sub3"]["cborHex"].as_str().unwrap();
                let sub = hex::decode(sub).unwrap();
                let mut d = minicbor::Decoder::new(&sub);
                d.array().unwrap();
                let start = d.position();
                d.skip().unwrap();
                let id = dugite_primitives::hash::blake2b_256(&sub[start..d.position()]);
                assert!(warning.contains(&id.to_hex()), "{warning}");
                assert!(warning.ends_with(": 7000000 Lovelace"), "{warning}");
            } else {
                assert!(warnings.is_empty(), "{}: {error}", case["name"]);
            }
        }
    }
    // The era of the command is that of the transaction, and the node must be in it.
    let args = [
        "--tx-in",
        "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1#0",
        "--change-address",
        "addr_test1vpu8s7rc0pu8s7rc0pu8s7rc0pu8s7rc0pu8s7rc0pu8s7q8e2nap",
    ];
    let error = setup
        .build_without_change(&args.map(str::to_string))
        .unwrap_err();
    assert!(error.contains("the node is in era 7"), "{error}");
}
