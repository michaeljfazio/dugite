//! Byte-for-byte parity of the cardano-cli 11.7.0.0 commands dugite-cli
//! implements: `debug certificate view`, `dijkstra stake-pool
//! bls-registration-certificate offline` and `dijkstra sub-transaction
//! {build-raw, sign, witness, assemble, txid}`.
//!
//! Every expected file under `tests/golden/cli-11.7/` is the output of the
//! real cardano-cli 11.7.0.0 (the cli shipped with cardano-node 11.2.2),
//! written by `gen-certificates.sh` and `gen-subtx.sh` in that directory.
//! The inputs (keys, certificates, `subtx/*.args`) sit next to them. Each
//! test runs dugite-cli on the same input from that directory and compares
//! the bytes.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/cli-11.7")
}

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("cli-11.7")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn dugite(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .current_dir(golden())
        .args(args)
        .output()
        .expect("run dugite-cli")
}

fn ok(args: &[&str]) -> Output {
    let o = dugite(args);
    assert!(
        o.status.success(),
        "dugite-cli {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    o
}

#[track_caller]
fn same(expected: &str, actual: &[u8]) {
    let want = std::fs::read(golden().join(expected)).unwrap();
    assert!(
        want == actual,
        "{expected}: dugite-cli differs from cardano-cli 11.7.0.0\n--- cardano-cli\n{}\n--- dugite-cli\n{}",
        String::from_utf8_lossy(&want),
        String::from_utf8_lossy(actual)
    );
}

#[track_caller]
fn same_file(expected: &str, actual: &Path) {
    same(expected, &std::fs::read(actual).unwrap());
}

fn certificate_names() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(golden().join("certs"))
        .unwrap()
        .filter_map(|e| {
            let n = e.unwrap().file_name().into_string().unwrap();
            n.strip_suffix(".cert").map(str::to_string)
        })
        .collect();
    v.sort();
    v
}

#[test]
fn certificate_view_json_and_yaml() {
    let names = certificate_names();
    // Every certificate kind cardano-cli 11.7 can write, plus Conway's
    // deposit-less tags 0 and 1.
    assert!(names.len() >= 28, "only {} certificates", names.len());
    for n in &names {
        let f = format!("certs/{n}.cert");
        same(
            &format!("certs/{n}.view.json"),
            &ok(&["debug", "certificate", "view", "--certificate-file", &f]).stdout,
        );
        same(
            &format!("certs/{n}.view.json"),
            &ok(&[
                "debug",
                "certificate",
                "view",
                "--output-json",
                "--certificate-file",
                &f,
            ])
            .stdout,
        );
        same(
            &format!("certs/{n}.view.yaml"),
            &ok(&[
                "debug",
                "certificate",
                "view",
                "--output-yaml",
                "--certificate-file",
                &f,
            ])
            .stdout,
        );
    }
}

#[test]
fn certificate_view_out_file() {
    let dir = scratch("view-out");
    let out = dir.join("v.json");
    let o = ok(&[
        "debug",
        "certificate",
        "view",
        "--certificate-file",
        "certs/pool-reg.cert",
        "--out-file",
        out.to_str().unwrap(),
    ]);
    assert!(o.stdout.is_empty());
    same_file("certs/pool-reg.view.json", &out);
}

#[test]
fn bls_registration_certificate_offline() {
    let dir = scratch("bls");
    for (name, cert, key) in [
        ("from-conway", "certs/pool-reg.cert", "keys/bls2.skey"),
        ("from-dijkstra", "certs/pool-reg-bls.cert", "keys/bls2.skey"),
        ("same-key", "certs/pool-reg-bls.cert", "keys/bls1.skey"),
    ] {
        let out = dir.join(format!("{name}.cert"));
        let o = ok(&[
            "dijkstra",
            "stake-pool",
            "bls-registration-certificate",
            "offline",
            "--registration-certificate-file",
            cert,
            "--bls-signing-key-file",
            key,
            "--out-file",
            out.to_str().unwrap(),
        ]);
        same_file(&format!("bls/{name}.cert"), &out);
        same(&format!("bls/{name}.stderr"), &o.stderr);
    }
}

#[test]
fn bls_registration_refuses_a_non_registration() {
    let dir = scratch("bls-not-reg");
    let out = dir.join("x.cert");
    let o = dugite(&[
        "dijkstra",
        "stake-pool",
        "bls-registration-certificate",
        "offline",
        "--registration-certificate-file",
        "certs/pool-retire.cert",
        "--bls-signing-key-file",
        "keys/bls2.skey",
        "--out-file",
        out.to_str().unwrap(),
    ]);
    let rc = std::fs::read_to_string(golden().join("bls/not-reg.rc")).unwrap();
    assert_eq!(o.status.code().unwrap().to_string(), rc.trim());
    // cardano-cli's first line; the rest of its stderr is a Haskell call
    // stack.
    let want = std::fs::read_to_string(golden().join("bls/not-reg.stderr")).unwrap();
    let first = want.lines().find(|l| l.starts_with("Error: ")).unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains(first));
    assert!(!out.exists(), "no output may be written");
}

fn subtx_cases() -> Vec<(String, Vec<String>)> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(golden().join("subtx")).unwrap() {
        let n = e.unwrap().file_name().into_string().unwrap();
        if let Some(name) = n.strip_suffix(".args") {
            let args = std::fs::read_to_string(golden().join("subtx").join(&n))
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect();
            v.push((name.to_string(), args));
        }
    }
    v.sort();
    assert_eq!(v.len(), 3, "minimal, full, nodonation");
    v
}

#[test]
fn sub_transaction_build_raw_and_canonical() {
    let dir = scratch("build-raw");
    for (name, args) in subtx_cases() {
        for canonical in [false, true] {
            let out = dir.join(format!("{name}-{canonical}.raw"));
            let mut a = vec!["dijkstra", "sub-transaction", "build-raw"];
            a.extend(args.iter().map(String::as_str));
            if canonical {
                a.push("--out-canonical-cbor");
            }
            a.extend(["--out-file", out.to_str().unwrap()]);
            ok(&a);
            let expected = if canonical {
                format!("subtx/{name}.canonical.raw")
            } else {
                format!("subtx/{name}.raw")
            };
            same_file(&expected, &out);
        }
    }
}

#[test]
fn sub_transaction_txid() {
    for (name, _) in subtx_cases() {
        let raw = format!("subtx/{name}.raw");
        let signed = format!("subtx/{name}.signed");
        let st = ["dijkstra", "sub-transaction", "txid"];
        let run = |extra: &[&str]| {
            let mut a = st.to_vec();
            a.extend_from_slice(extra);
            ok(&a).stdout
        };
        same(
            &format!("subtx/{name}.txid.json"),
            &run(&["--sub-tx-file", &raw]),
        );
        same(
            &format!("subtx/{name}.txid.json"),
            &run(&["--sub-tx-file", &raw, "--output-json"]),
        );
        same(
            &format!("subtx/{name}.txid.text"),
            &run(&["--sub-tx-file", &raw, "--output-text"]),
        );
        same(
            &format!("subtx/{name}.txid.yaml"),
            &run(&["--sub-tx-file", &raw, "--output-yaml"]),
        );
        same(
            &format!("subtx/{name}.signed.txid.json"),
            &run(&["--signed-sub-tx-file", &signed]),
        );
    }
}

#[test]
fn sub_transaction_sign_witness_assemble() {
    let dir = scratch("sign");
    for (name, _) in subtx_cases() {
        let raw = format!("subtx/{name}.raw");
        let p = |s: &str| dir.join(format!("{name}.{s}"));
        let signed = p("signed");
        ok(&[
            "dijkstra",
            "sub-transaction",
            "sign",
            "--sub-tx-file",
            &raw,
            "--signing-key-file",
            "keys/pay.skey",
            "--signing-key-file",
            "keys/stake.skey",
            "--signing-key-file",
            "keys/pay2.skey",
            "--out-file",
            signed.to_str().unwrap(),
        ]);
        same_file(&format!("subtx/{name}.signed"), &signed);

        let nokeys = p("signed-nokeys");
        ok(&[
            "dijkstra",
            "sub-transaction",
            "sign",
            "--sub-tx-file",
            &raw,
            "--out-file",
            nokeys.to_str().unwrap(),
        ]);
        same_file(&format!("subtx/{name}.signed-nokeys"), &nokeys);

        for who in ["pay", "stake"] {
            let w = p(&format!("{who}.witness"));
            ok(&[
                "dijkstra",
                "sub-transaction",
                "witness",
                "--sub-tx-file",
                &raw,
                "--signing-key-file",
                &format!("keys/{who}.skey"),
                "--out-file",
                w.to_str().unwrap(),
            ]);
            same_file(&format!("subtx/{name}.{who}.witness"), &w);
        }

        let assembled = p("assembled");
        ok(&[
            "dijkstra",
            "sub-transaction",
            "assemble",
            "--sub-tx-file",
            &raw,
            "--witness-file",
            &format!("subtx/{name}.stake.witness"),
            "--witness-file",
            &format!("subtx/{name}.pay.witness"),
            "--out-file",
            assembled.to_str().unwrap(),
        ]);
        same_file(&format!("subtx/{name}.assembled"), &assembled);
    }
}

#[track_caller]
fn refused_like_cardano_cli(o: &Output, case: &str, out: &Path) {
    let rc = std::fs::read_to_string(golden().join(format!("{case}.rc"))).unwrap();
    assert_eq!(o.status.code().unwrap().to_string(), rc.trim(), "{case}");
    let want = std::fs::read_to_string(golden().join(format!("{case}.stderr"))).unwrap();
    // cardano-cli's error line: `Error: ...` from a command, or the last
    // line of an optparse error (`invalid address: ...`). The rest of its
    // stderr is a Haskell call stack or the usage text.
    let first = want
        .lines()
        .find(|l| l.starts_with("Error: ") || l.starts_with("invalid address: "))
        .unwrap();
    let got = String::from_utf8_lossy(&o.stderr);
    assert!(got.contains(first), "want {first:?}, got {got:?}");
    assert!(!out.exists(), "no output may be written");
}

#[test]
fn sub_transaction_assemble_rejects_a_foreign_witness() {
    let dir = scratch("bad-witness");
    let out = dir.join("bad.assembled");
    let o = dugite(&[
        "dijkstra",
        "sub-transaction",
        "assemble",
        "--sub-tx-file",
        "subtx/full.raw",
        "--witness-file",
        "subtx/minimal.pay.witness",
        "--out-file",
        out.to_str().unwrap(),
    ]);
    refused_like_cardano_cli(&o, "subtx/bad-witness", &out);
}

#[test]
fn sub_transaction_build_raw_rejects_duplicate_guards() {
    let dir = scratch("dup-guards");
    let out = dir.join("dup.raw");
    // The guard key hash cardano-cli used (`address key-hash` of pay2.vkey).
    let want = std::fs::read_to_string(golden().join("subtx/dup-guards.stderr")).unwrap();
    let pkh = want
        .split("keyHash-")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let minimal = std::fs::read_to_string(golden().join("subtx/minimal.args")).unwrap();
    let mut a: Vec<String> = ["dijkstra", "sub-transaction", "build-raw"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    a.extend(minimal.lines().map(str::to_string));
    a.extend([
        "--guard-key-hash".into(),
        pkh.clone(),
        "--guard-key-hash".into(),
        pkh,
    ]);
    a.extend(["--out-file".into(), out.to_str().unwrap().to_string()]);
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    refused_like_cardano_cli(&dugite(&a), "subtx/dup-guards", &out);
}

/// An option cardano-cli has but dugite-cli does not implement must be
/// refused, with nothing written, never silently ignored.
#[test]
fn sub_transaction_build_raw_refuses_unimplemented_options() {
    let dir = scratch("unimplemented");
    let minimal = std::fs::read_to_string(golden().join("subtx/minimal.args")).unwrap();
    for extra in [
        vec![
            "--mint",
            "1 00000000000000000000000000000000000000000000000000000000",
        ],
        vec!["--metadata-json-file", "x.json"],
        vec!["--tx-out-inline-datum-value", "1"],
        vec!["--withdrawal-script-file", "keys/script.json"],
        vec!["--vote-file", "x.vote"],
    ] {
        let out = dir.join("x.raw");
        let mut a = vec!["dijkstra", "sub-transaction", "build-raw"];
        a.extend(minimal.lines());
        a.extend(extra.iter().copied());
        a.extend(["--out-file", out.to_str().unwrap()]);
        let o = dugite(&a);
        assert!(!o.status.success(), "{extra:?} accepted");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("does not implement"), "{extra:?}: {err}");
        assert!(!out.exists(), "{extra:?}: output written");
    }
}

/// `sign` refuses a Byron key before it reads the sub-transaction: the
/// golden's `--sub-tx-file` does not exist, and cardano-cli still reports
/// the Byron key.
#[test]
fn sub_transaction_sign_refuses_a_byron_key_first() {
    let dir = scratch("byron-sign");
    let out = dir.join("sign.out");
    let o = dugite(&[
        "dijkstra",
        "sub-transaction",
        "sign",
        "--sub-tx-file",
        "byron/does-not-exist.raw",
        "--signing-key-file",
        "keys/pay.skey",
        "--signing-key-file",
        "keys/byron.skey",
        "--out-file",
        out.to_str().unwrap(),
    ]);
    refused_like_cardano_cli(&o, "byron/sign", &out);
}

#[test]
fn sub_transaction_witness_refuses_a_byron_key() {
    let dir = scratch("byron-witness");
    let out = dir.join("witness.out");
    let o = dugite(&[
        "dijkstra",
        "sub-transaction",
        "witness",
        "--sub-tx-file",
        "subtx/minimal.raw",
        "--signing-key-file",
        "keys/byron.skey",
        "--out-file",
        out.to_str().unwrap(),
    ]);
    refused_like_cardano_cli(&o, "byron/witness", &out);
}

/// Every address cardano-cli's `--tx-out` / `--withdrawal` parser refuses
/// (truncated, trailing bytes, wrong header type, network id 2, network vs
/// HRP mismatch, bech32m) is refused by dugite-cli the same way, with
/// nothing written.
#[test]
fn sub_transaction_build_raw_refuses_bad_addresses() {
    let dir = scratch("badaddr");
    let mut names: Vec<String> = std::fs::read_dir(golden().join("badaddr"))
        .unwrap()
        .filter_map(|e| {
            let n = e.unwrap().file_name().into_string().unwrap();
            n.strip_suffix(".args").map(str::to_string)
        })
        .collect();
    names.sort();
    assert_eq!(names.len(), 16, "{names:?}");
    for name in names {
        let args = std::fs::read_to_string(golden().join(format!("badaddr/{name}.args"))).unwrap();
        let out = dir.join(format!("{name}.raw"));
        let mut a = vec!["dijkstra", "sub-transaction", "build-raw"];
        a.extend(args.lines());
        a.extend(["--out-file", out.to_str().unwrap()]);
        refused_like_cardano_cli(&dugite(&a), &format!("badaddr/{name}"), &out);
    }
}
