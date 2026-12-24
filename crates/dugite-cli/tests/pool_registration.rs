//! `stake-pool registration-certificate` against the pool certificates that cardano-cli 11.7 wrote
//! from the same keys and values (`golden/cli-11.7`, see `gen-certificates.sh` there).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const HASH: &str = "0000000000000000000000000000000000000000000000000000000000000001";

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/cli-11.7")
}

/// With the network, which every certificate needs: mainnet unless `more` has `--testnet`.
fn register(out_file: &Path, pledge: &str, cost: &str, margin: &str, more: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .current_dir(golden())
        .args(["stake-pool", "registration-certificate"])
        .args(["--cold-verification-key-file", "keys/cold.vkey"])
        .args(["--vrf-verification-key-file", "keys/vrf.vkey"])
        .args(["--reward-account-verification-key-file", "keys/stake.vkey"])
        .args(["--pledge", pledge, "--cost", cost, "--margin", margin])
        .args(more)
        .args(
            ["--mainnet"]
                .iter()
                .filter(|_| !more.contains(&"--testnet")),
        )
        .arg("--out-file")
        .arg(out_file)
        .output()
        .unwrap()
}

fn cbor_hex(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap();
    let envelope: serde_json::Value = serde_json::from_str(&text).unwrap();
    envelope["cborHex"].as_str().unwrap().to_string()
}

fn recorded(name: &str) -> String {
    cbor_hex(&golden().join("certs").join(name))
}

const PORT: &str = "--pool-relay-port";
const OWNER: [&str; 2] = ["--pool-owner-verification-key-file", "keys/stake.vkey"];

#[test]
fn the_certificates_are_those_of_cardano_cli() {
    let dir = tempfile::tempdir().unwrap();
    let out_file = dir.path().join("pool.cert");

    let out = register(
        &out_file,
        "1000",
        "340000000",
        "0.05",
        &[
            OWNER[0],
            OWNER[1],
            "--pool-relay-ipv4",
            "1.2.3.4",
            "--pool-relay-port",
            "3001",
            "--single-host-pool-relay",
            "relay.example.com",
            "--pool-relay-port",
            "3002",
            "--multi-host-pool-relay",
            "srv.example.com",
            "--metadata-url",
            "https://example.com/pool.json",
            "--metadata-hash",
            HASH,
            "--testnet",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(cbor_hex(&out_file), recorded("pool-reg.cert"));

    let out = register(&out_file, "0", "170000000", "1/3", &OWNER);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(cbor_hex(&out_file), recorded("pool-reg-min.cert"));

    // One relay with two addresses
    let two_addresses = [
        "--pool-relay-ipv6",
        "2001:db8:0:1::abcd",
        "--pool-relay-ipv4",
        "10.0.0.1",
        "--pool-relay-port",
        "1",
        "--testnet",
    ];
    let more = [&OWNER[..], &two_addresses].concat();
    let out = register(&out_file, "0", "170000000", "0", &more);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(cbor_hex(&out_file), recorded("pool-reg-ipv6.cert"));
}

/// cardano-cli 11.7 refuses each of these (70000 excepted: it writes port 4464).
#[test]
fn a_value_that_is_not_understood_writes_no_certificate() {
    let url = "https://example.com/pool.json";
    let long = "a".repeat(129);
    let cases: Vec<(&str, Vec<&str>)> = vec![
        ("0.1", vec!["--pool-relay-ipv4", "10.0.0.256", PORT, "3001"]),
        ("0.1", vec!["--pool-relay-ipv4", "10.0.0.1"]),
        ("0.1", vec!["--pool-relay-ipv4", "10.0.0.1:3001"]),
        ("0.1", vec!["--pool-relay-ipv4", "10.0.0.1", PORT, "70000"]),
        ("0.1", vec!["--pool-relay-ipv4", "10.0.0.1", PORT, "x"]),
        ("0.1", vec!["--single-host-pool-relay", "a.example.com"]),
        (
            "0.1",
            vec!["--single-host-pool-relay", "a.example.com:3001"],
        ),
        (
            "0.1",
            vec!["--single-host-pool-relay", "a.example.com", PORT, "60001x"],
        ),
        ("0.1", vec!["--single-host-pool-relay", &long, PORT, "1"]),
        ("0.1", vec!["--multi-host-pool-relay", &long]),
        ("0.1", vec![PORT, "3001"]),
        ("0.1", vec!["--metadata-url", url]),
        ("0.1", vec!["--metadata-hash", HASH]),
        (
            "0.1",
            vec!["--metadata-url", url, "--metadata-hash", "aabb"],
        ),
        (
            "0.1",
            vec!["--metadata-url", &long, "--metadata-hash", HASH],
        ),
        ("1.5", vec![]),
        ("NaN", vec![]),
        ("5e-20", vec![]),
    ];
    let dir = tempfile::tempdir().unwrap();
    let out_file = dir.path().join("pool.cert");
    for (margin, more) in cases {
        let more = [&OWNER[..], &more].concat();
        let out = register(&out_file, "0", "170000000", margin, &more);
        assert!(!out.status.success(), "{margin} {more:?}: {out:?}");
        assert!(!out_file.exists(), "{margin} {more:?}");
    }
    let out = register(&out_file, "0", "170000000", "0.1", &[]);
    assert!(!out.status.success(), "a pool without an owner: {out:?}");
}
