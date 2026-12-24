//! Transaction metadata parity with cardano-cli 11.7.0.0.
//!
//! Every input under `tests/golden/tx-metadata/` was given to
//! `cardano-cli conway transaction build-raw` (cardano-cli 11.7.0.0, as
//! shipped with cardano-node 11.2.2). Next to each input is what cardano-cli
//! produced:
//!
//! * `<case>.aux`: the transaction's auxiliary data, hex, or `none` when
//!   cardano-cli attached none;
//! * `<case>.err`: the error cardano-cli printed (its `Command failed` line
//!   and Haskell call stack removed).
//!
//! `*.json` inputs go through `--metadata-json-file` (`d_*` cases with
//! `--json-metadata-detailed-schema`), `*.cbor` inputs through
//! `--metadata-cbor-file`. The tests run the real `dugite-cli` binary on the
//! same command line and require the same auxiliary data, an auxiliary data
//! hash (body key 7) equal to its Blake2b-256, and the same error text.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TX_IN: &str = "0000000000000000000000000000000000000000000000000000000000000000#0";
const TX_OUT: &str = "addr_test1vp2fg770ddmqxxduasjsas39l5wwvwa04nj8ud95fde7f7guscp6v+1000000";

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/tx-metadata")
}

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("tx-metadata")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn dugite(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .current_dir(golden_dir())
        .args(args)
        .output()
        .expect("run dugite-cli")
}

/// `conway transaction build-raw` with the fixed input/output/fee plus
/// `extra`, writing to `out`.
fn build_raw(extra: &[&str], out: &Path) -> Output {
    let mut args = vec![
        "conway",
        "transaction",
        "build-raw",
        "--tx-in",
        TX_IN,
        "--tx-out",
        TX_OUT,
        "--fee",
        "200000",
    ];
    args.extend_from_slice(extra);
    args.extend(["--out-file", out.to_str().unwrap()]);
    dugite(&args)
}

/// The auxiliary data hash in a transaction body (key 7), if any.
fn aux_data_hash(body: &[u8]) -> Option<Vec<u8>> {
    let mut d = minicbor::Decoder::new(body);
    let n = d.map().unwrap().expect("definite body map");
    for _ in 0..n {
        let key = d.u32().unwrap();
        if key == 7 {
            return Some(d.bytes().unwrap().to_vec());
        }
        d.skip().unwrap();
    }
    None
}

/// The auxiliary data a `build-raw` output carries, checked against the
/// hash in its body.
fn built_aux_data(out: &Path) -> Option<Vec<u8>> {
    let env: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out).unwrap()).unwrap();
    let tx = hex::decode(env["cborHex"].as_str().unwrap()).unwrap();
    let mut d = minicbor::Decoder::new(&tx);
    assert_eq!(d.array().unwrap(), Some(4));
    d.skip().unwrap();
    let body = &tx[1..d.position()];
    d.skip().unwrap(); // witnesses
    assert!(d.bool().unwrap());
    let aux = &tx[d.position()..];
    let aux = (aux != [0xf6]).then(|| aux.to_vec());
    let hash = aux_data_hash(body);
    match &aux {
        Some(aux) => assert_eq!(
            hash.as_deref(),
            Some(
                blake2b_simd::Params::new()
                    .hash_length(32)
                    .hash(aux)
                    .as_bytes()
            ),
            "body key 7 is not the Blake2b-256 of the auxiliary data"
        ),
        None => assert_eq!(hash, None, "aux data hash without aux data"),
    }
    aux
}

fn metadata_args(case: &str) -> Vec<&str> {
    let mut a = Vec::new();
    if case.starts_with("d_") {
        a.push("--json-metadata-detailed-schema");
    }
    a.push(if case.ends_with(".cbor") {
        "--metadata-cbor-file"
    } else {
        "--metadata-json-file"
    });
    a.push(case);
    a
}

#[test]
fn metadata_matches_cardano_cli_goldens() {
    let dir = scratch("goldens");
    let mut cases: Vec<String> = std::fs::read_dir(golden_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".json") || n.ends_with(".cbor"))
        .collect();
    cases.sort();
    assert!(cases.len() >= 50, "golden inputs missing: {}", cases.len());

    let mut failures = Vec::new();
    for case in &cases {
        let stem = case.rsplit_once('.').unwrap().0;
        let out = dir.join(format!("{case}.out"));
        let o = build_raw(&metadata_args(case), &out);
        let aux_golden = golden_dir().join(format!("{stem}.aux"));
        let err_golden = golden_dir().join(format!("{stem}.err"));
        if aux_golden.exists() {
            let want = std::fs::read_to_string(&aux_golden).unwrap();
            let want = want.trim();
            if !o.status.success() {
                failures.push(format!(
                    "{case}: refused, cardano-cli accepts: {}",
                    String::from_utf8_lossy(&o.stderr)
                ));
                continue;
            }
            let got = built_aux_data(&out).map(hex::encode);
            let got = got.as_deref().unwrap_or("none");
            if got != want {
                failures.push(format!(
                    "{case}: aux data\n  dugite      {got}\n  cardano-cli {want}"
                ));
            }
        } else {
            let want = std::fs::read_to_string(&err_golden)
                .unwrap_or_else(|_| panic!("{case}: no .aux or .err golden"));
            // The one difference: cardano-cli shows the bytes of the 22 euro signs as characters,
            // U+0082 among them, and prints it as it is. dugite-cli escapes it.
            let controls = want.matches(|c: char| c.is_control() && c != '\n').count();
            let euros = if case == "mb66_euro.json" { 22 } else { 0 };
            assert_eq!(controls, euros, "{case}: control characters in the golden");
            assert_eq!(want.matches('\u{82}').count(), euros, "{case}: U+0082");
            let want = want.replace('\u{82}', "\\u{82}");
            if o.status.success() {
                failures.push(format!("{case}: accepted, cardano-cli refuses"));
                continue;
            }
            assert!(!out.exists(), "{case}: output written on error");
            let got = String::from_utf8_lossy(&o.stderr);
            if got.trim() != want.trim() {
                failures.push(format!(
                    "{case}: error text\n  dugite      {}\n  cardano-cli {}",
                    got.trim(),
                    want.trim()
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ from cardano-cli:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}

/// The issue's own example: a user label must appear at the top level of
/// the metadata, not under label 0. cardano-cli 11.7.0.0 bytes.
#[test]
fn metadata_label_is_not_nested_under_label_zero() {
    let dir = scratch("label");
    let out = dir.join("tx.raw");
    let o = build_raw(&["--metadata-json-file", "ok_674.json"], &out);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        hex::encode(built_aux_data(&out).unwrap()),
        "d90103a100a11902a2a1636d7367816f48656c6c6f2c2043617264616e6f21"
    );
}

/// cardano-cli merges metadata files with `mconcat`, a left-biased union in
/// command-line order, across both flags. Expected bytes from cardano-cli
/// 11.7.0.0 for the same three command lines.
#[test]
fn metadata_files_merge_first_wins_in_command_line_order() {
    let dir = scratch("merge");
    let a = dir.join("a.json");
    let b = dir.join("b.cbor");
    let c = dir.join("c.json");
    std::fs::write(&a, r#"{"1": "a", "2": "a"}"#).unwrap();
    std::fs::write(&b, hex::decode("a2016162036162").unwrap()).unwrap();
    std::fs::write(&c, r#"{"1": "c", "4": "c"}"#).unwrap();
    let (a, b, c) = (
        a.to_str().unwrap(),
        b.to_str().unwrap(),
        c.to_str().unwrap(),
    );
    for (args, want) in [
        (
            vec![
                "--metadata-cbor-file",
                b,
                "--metadata-json-file",
                a,
                "--metadata-json-file",
                c,
            ],
            "d90103a100a4016162026161036162046163",
        ),
        (
            vec![
                "--metadata-json-file",
                c,
                "--metadata-cbor-file",
                b,
                "--metadata-json-file",
                a,
            ],
            "d90103a100a4016163026161036162046163",
        ),
        // `--metadata-file` is cardano-cli's hidden backward-compatible name.
        (
            vec!["--metadata-file", a, "--metadata-cbor-file", b],
            "d90103a100a3016161026161036162",
        ),
    ] {
        let out = dir.join("tx.raw");
        let o = build_raw(&args, &out);
        assert!(
            o.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(hex::encode(built_aux_data(&out).unwrap()), want, "{args:?}");
    }
}

/// The signed transaction carries the same auxiliary data as its body hash
/// commits to.
#[test]
fn signed_transaction_carries_the_auxiliary_data() {
    let dir = scratch("sign");
    let skey = dir.join("pay.skey");
    let vkey = dir.join("pay.vkey");
    let o = dugite(&[
        "address",
        "key-gen",
        "--verification-key-file",
        vkey.to_str().unwrap(),
        "--signing-key-file",
        skey.to_str().unwrap(),
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let body = dir.join("tx.raw");
    let o = build_raw(&["--metadata-json-file", "golden_noschema.json"], &body);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let aux = built_aux_data(&body).unwrap();
    let signed = dir.join("tx.signed");
    let o = dugite(&[
        "conway",
        "transaction",
        "sign",
        "--tx-body-file",
        body.to_str().unwrap(),
        "--signing-key-file",
        skey.to_str().unwrap(),
        "--out-file",
        signed.to_str().unwrap(),
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let env: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&signed).unwrap()).unwrap();
    let tx = hex::decode(env["cborHex"].as_str().unwrap()).unwrap();
    let mut d = minicbor::Decoder::new(&tx);
    assert_eq!(d.array().unwrap(), Some(4));
    d.skip().unwrap(); // body
    d.skip().unwrap(); // witnesses
    assert!(d.bool().unwrap());
    assert_eq!(&tx[d.position()..], aux.as_slice());
    assert_eq!(
        hex::encode(&aux),
        std::fs::read_to_string(golden_dir().join("golden_noschema.aux"))
            .unwrap()
            .trim()
    );
}

#[test]
fn metadata_schema_flags_are_exclusive() {
    let dir = scratch("schema-flags");
    let out = dir.join("tx.raw");
    let o = build_raw(
        &[
            "--json-metadata-no-schema",
            "--json-metadata-detailed-schema",
            "--metadata-json-file",
            "ok_674.json",
        ],
        &out,
    );
    assert!(!o.status.success());
    assert!(!out.exists());
}

/// Input that is not JSON at all is refused. (cardano-cli's text here comes
/// from its JSON parser, aeson, and is not reproduced.)
#[test]
fn malformed_json_metadata_is_refused() {
    let dir = scratch("malformed");
    for (name, text) in [
        ("notjson.json", "not json\n"),
        ("trailing.json", "{\"1\": 1} x"),
        ("unterminated.json", "{\"1\": [1, 2"),
    ] {
        let f = dir.join(name);
        std::fs::write(&f, text).unwrap();
        let out = dir.join("tx.raw");
        let o = build_raw(&["--metadata-json-file", f.to_str().unwrap()], &out);
        assert!(!o.status.success(), "{name} accepted");
        assert!(!out.exists(), "{name}: output written");
    }
}

/// dugite's nesting bound (`tx_metadata::MAX_DEPTH`).
const MAX_DEPTH: usize = 65_536;

/// Inputs nested `MAX_DEPTH` deep, in JSON under both schemas and in CBOR.
/// cardano-cli 11.7.0.0 accepts all three, and for each it attaches
/// `d90103a100a101` + `81` x 65535 + `80` (captured and compared in full).
fn deep_inputs(dir: &Path, depth: usize) -> Vec<(Vec<String>, String)> {
    let plain = dir.join("deep.json");
    std::fs::write(
        &plain,
        format!("{{\"1\": {}{}}}", "[".repeat(depth), "]".repeat(depth)),
    )
    .unwrap();
    let detailed = dir.join("deep-detailed.json");
    std::fs::write(
        &detailed,
        format!(
            "{{\"1\": {{\"list\": [{}{}]}}}}",
            "{\"list\": [".repeat(depth - 1),
            "]}".repeat(depth - 1)
        ),
    )
    .unwrap();
    let cbor = dir.join("deep.cbor");
    let mut bytes = vec![0xa1, 0x01];
    bytes.extend(std::iter::repeat_n(0x81, depth - 1));
    bytes.push(0x80);
    std::fs::write(&cbor, bytes).unwrap();
    let p = |f: &PathBuf| f.to_str().unwrap().to_string();
    vec![
        (
            vec!["--metadata-json-file".into(), p(&plain)],
            "plain".into(),
        ),
        (
            vec![
                "--json-metadata-detailed-schema".into(),
                "--metadata-json-file".into(),
                p(&detailed),
            ],
            "detailed".into(),
        ),
        (vec!["--metadata-cbor-file".into(), p(&cbor)], "cbor".into()),
    ]
}

/// Metadata nested `MAX_DEPTH` deep is accepted and attached exactly as
/// cardano-cli attaches it. The work runs on a thread with its own stack, so
/// a small main-thread stack must not matter: the test runs the binary under
/// `ulimit -s 2048` (2 MiB, the smallest an unoptimised dugite-cli starts
/// with at all).
#[test]
fn metadata_nested_to_the_bound_matches_cardano_cli() {
    let dir = scratch("deep");
    let want = format!("d90103a100a101{}80", "81".repeat(MAX_DEPTH - 1));
    for (meta, what) in deep_inputs(&dir, MAX_DEPTH) {
        let out = dir.join(format!("{what}.raw"));
        let mut cmd = format!(
            "ulimit -s 2048 && exec '{}' conway transaction build-raw --tx-in {TX_IN} \
             --tx-out {TX_OUT} --fee 200000",
            env!("CARGO_BIN_EXE_dugite-cli")
        );
        for a in &meta {
            cmd.push_str(&format!(" '{a}'"));
        }
        cmd.push_str(&format!(" --out-file '{}'", out.display()));
        let o = Command::new("sh").arg("-c").arg(&cmd).output().unwrap();
        assert!(
            o.status.success(),
            "{what}: {:?} {}",
            o.status,
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(
            hex::encode(built_aux_data(&out).unwrap()) == want,
            "{what}: auxiliary data differs from cardano-cli"
        );
    }
}

/// One level past the bound is refused, with nothing written: CBOR nested
/// `MAX_DEPTH + 1` deep, and JSON nested past `2 * MAX_DEPTH + 1` (the JSON
/// bound, which leaves room for the detailed schema's two JSON levels per
/// metadata level). cardano-cli has no bound; this is the one place dugite
/// refuses what it accepts, and only for metadata deeper than four
/// maximum-size transactions could hold.
#[test]
fn metadata_nested_past_the_bound_is_refused() {
    let dir = scratch("too-deep");
    let json = dir.join("deep.json");
    let depth = 2 * MAX_DEPTH + 2;
    std::fs::write(
        &json,
        format!("{{\"1\": {}{}}}", "[".repeat(depth), "]".repeat(depth)),
    )
    .unwrap();
    let cbor = dir.join("deep.cbor");
    let mut bytes = vec![0xa1, 0x01];
    bytes.extend(std::iter::repeat_n(0x81, MAX_DEPTH));
    bytes.push(0x80);
    std::fs::write(&cbor, bytes).unwrap();
    for (flag, file) in [
        ("--metadata-json-file", &json),
        ("--metadata-cbor-file", &cbor),
    ] {
        let out = dir.join("tx.raw");
        let o = build_raw(&[flag, file.to_str().unwrap()], &out);
        assert!(!o.status.success(), "{flag}: accepted");
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("nested too deeply"),
            "{flag}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(!out.exists(), "{flag}: output written");
    }
}
