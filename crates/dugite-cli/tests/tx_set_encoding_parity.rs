//! Set-typed transaction fields: byte parity with cardano-cli 11.7.0.0.
//!
//! cardano-cli hands the transaction to the ledger encoder (cardano-ledger
//! rev 95b369053fd3), so a `Set` field is written by `encodeSet`: `tag(258)`
//! at PV >= 9, the elements in ascending `Ord` order with duplicates gone,
//! a definite array up to 23 elements and an indefinite one above
//! (`Encoder.hs` L442-443, L464-467, L479-490). An `OSet` (certificates,
//! proposal procedures) is tagged the same way but keeps insertion order,
//! first occurrence winning (`Data/OSet/Strict.hs` L112-113, L170-175,
//! L198-199). Body keys follow `encodeTxBodyRaw` (`Conway/TxBody.hs`
//! L598-617), witness-set keys `AlonzoTxWitsRaw`'s encoder (`TxWits.hs`
//! L535-549).
//!
//! The goldens under `tests/golden/tx-set-encoding/` were written by
//! cardano-cli 11.7.0.0 (cardano-node 11.2.2) with `gen.sh` there. Each test
//! runs the real `dugite-cli` binary on the same command line and requires
//! the same bytes.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TX_OUT: &str = "addr_test1vp2fg770ddmqxxduasjsas39l5wwvwa04nj8ud95fde7f7guscp6v+1000000";

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/tx-set-encoding")
}

fn golden(name: &str) -> String {
    std::fs::read_to_string(golden_dir().join(name))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .trim()
        .to_string()
}

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("tx-set-encoding")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn dugite(args: &[&str]) -> Output {
    let o = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .current_dir(golden_dir())
        .args(args)
        .output()
        .expect("run dugite-cli");
    assert!(
        o.status.success(),
        "dugite-cli {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    o
}

/// A 32-byte transaction id whose value is `n`.
fn h(n: u32) -> String {
    format!("{n:064x}")
}

/// `<era> transaction build-raw` with `args`, a fixed output and fee; returns
/// the body hex.
fn build_raw(era: &[&str], args: &[String], out: &Path) -> String {
    let mut a: Vec<&str> = era.to_vec();
    a.extend(["transaction", "build-raw"]);
    a.extend(args.iter().map(String::as_str));
    a.extend(["--tx-out", TX_OUT, "--fee", "200000"]);
    a.extend(["--out-file", out.to_str().unwrap()]);
    dugite(&a);
    tx_part(&cbor_hex(out), 0)
}

fn cbor_hex(file: &Path) -> String {
    let env: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    env["cborHex"].as_str().unwrap().to_string()
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// The (key, raw value) entries of a definite CBOR map, in wire order.
fn map_entries(hex_map: &str) -> Vec<(u32, String)> {
    let b = hex::decode(hex_map).unwrap();
    let mut d = minicbor::Decoder::new(&b);
    let n = d.map().unwrap().expect("definite map");
    (0..n)
        .map(|_| {
            let k = d.u32().unwrap();
            let start = d.position();
            d.skip().unwrap();
            (k, hex::encode(&b[start..d.position()]))
        })
        .collect()
}

/// Element `i` of a transaction `[body, witnesses, valid, aux]`.
fn tx_part(tx_hex: &str, i: usize) -> String {
    let b = hex::decode(tx_hex).unwrap();
    let mut d = minicbor::Decoder::new(&b);
    d.array().unwrap();
    for _ in 0..i {
        d.skip().unwrap();
    }
    let start = d.position();
    d.skip().unwrap();
    hex::encode(&b[start..d.position()])
}

fn assert_hex_eq(case: &str, got: &str, want: &str) {
    assert!(
        got == want,
        "{case}: differs from cardano-cli 11.7.0.0\n  dugite      {got}\n  cardano-cli {want}"
    );
}

/// Inputs given out of order, one twice: the body carries them tagged,
/// ascending and once, under every era subcommand dugite-cli accepts that
/// cardano-cli 11.7 also has (`conway`, `latest`), and with no era prefix.
#[test]
fn inputs_out_of_order_are_sorted_tagged_and_deduplicated() {
    let dir = scratch("unsorted");
    let a = args(&[
        "--tx-in",
        &format!("{}#1", h(2)),
        "--tx-in",
        &format!("{}#3", h(1)),
        "--tx-in",
        &format!("{}#0", h(1)),
        "--tx-in",
        &format!("{}#0", h(1)),
    ]);
    let want = golden("inputs-unsorted.body");
    for era in [&["conway"][..], &["latest"][..], &[][..]] {
        let got = build_raw(era, &a, &dir.join("tx.raw"));
        assert_hex_eq(&format!("{era:?} inputs"), &got, &want);
    }
}

/// 23 inputs stay a definite array; 25 go indefinite (`9f .. ff`).
#[test]
fn inputs_above_23_use_an_indefinite_array() {
    let dir = scratch("inputs-threshold");
    let mut a23 = Vec::new();
    for i in (1..=23).rev() {
        a23.extend(["--tx-in".to_string(), format!("{}#0", h(i))]);
    }
    let got = build_raw(&["conway"], &a23, &dir.join("23.raw"));
    assert_hex_eq("23 inputs", &got, &golden("inputs-23.body"));

    let mut a25 = Vec::new();
    for i in (1..=25).rev() {
        a25.extend(["--tx-in".to_string(), format!("{}#{}", h(i), i % 3)]);
    }
    let got = build_raw(&["conway"], &a25, &dir.join("25.raw"));
    assert_hex_eq("25 inputs", &got, &golden("inputs-25.body"));
}

/// 24 collateral inputs, reference inputs and required signers.
#[test]
fn collateral_reference_inputs_and_signers_above_23() {
    let dir = scratch("sets-24");
    let mut a = args(&["--tx-in", &format!("{}#0", h(1))]);
    for i in (1..=24).rev() {
        a.extend([
            "--tx-in-collateral".to_string(),
            format!("{}#0", h(i + 100)),
            "--read-only-tx-in-reference".to_string(),
            format!("{}#1", h(i + 200)),
            "--required-signer-hash".to_string(),
            format!("{i:056x}"),
        ]);
    }
    let got = build_raw(&["conway"], &a, &dir.join("tx.raw"));
    assert_hex_eq("24 of each", &got, &golden("sets-24.body"));
}

fn mixed_args() -> Vec<String> {
    args(&[
        "--tx-in",
        &format!("{}#0", h(2)),
        "--tx-in",
        &format!("{}#5", h(1)),
        "--ttl",
        "1000",
        "--tx-in-collateral",
        &format!("{}#1", h(9)),
        "--tx-in-collateral",
        &format!("{}#0", h(3)),
        "--tx-in-collateral",
        &format!("{}#1", h(9)),
        "--required-signer-hash",
        "7daf0b1e26d97d74f28e665afa49966689476ffe7e496eaf9778852a",
        "--required-signer-hash",
        "79cdafc41f3c23e28a74074d00b19c1cd51111584d9106e664749138",
        "--required-signer-hash",
        "7daf0b1e26d97d74f28e665afa49966689476ffe7e496eaf9778852a",
        "--read-only-tx-in-reference",
        &format!("{}#2", h(8)),
        "--read-only-tx-in-reference",
        &format!("{}#7", h(4)),
        "--certificate-file",
        "stake1.reg.cert",
        "--certificate-file",
        "stake2.reg.cert",
        "--certificate-file",
        "stake1.reg.cert",
    ])
}

/// Collateral, required signers, reference inputs (Sets) and certificates
/// (an OSet, given in non-ascending order), each with a duplicate. Also pins the body key
/// order 0, 13, 18, 1, 2, 3, 4, 14.
#[test]
fn collateral_signers_reference_inputs_and_certificates() {
    let dir = scratch("mixed");
    let got = build_raw(&["conway"], &mixed_args(), &dir.join("tx.raw"));
    assert_hex_eq("mixed body", &got, &golden("mixed.body"));
}

/// Signed by two keys, one given twice: the vkey witnesses are one tagged
/// Set, ordered by key hash. The whole transaction, so the txid too, is
/// cardano-cli's.
#[test]
fn signed_with_two_keys_matches_cardano_cli() {
    let dir = scratch("signed");
    let raw = dir.join("tx.raw");
    build_raw(&["conway"], &mixed_args(), &raw);
    let signed = dir.join("tx.signed");
    dugite(&[
        "conway",
        "transaction",
        "sign",
        "--tx-body-file",
        raw.to_str().unwrap(),
        "--signing-key-file",
        "pay2.skey",
        "--signing-key-file",
        "pay1.skey",
        "--signing-key-file",
        "pay2.skey",
        "--out-file",
        signed.to_str().unwrap(),
    ]);
    assert_hex_eq("signed tx", &cbor_hex(&signed), &golden("mixed-signed.tx"));
}

/// The same two witnesses made separately and assembled (one witness file
/// given twice) give cardano-cli's transaction too.
#[test]
fn assembled_from_witness_files_matches_cardano_cli() {
    let dir = scratch("assembled");
    let raw = dir.join("tx.raw");
    build_raw(&["conway"], &mixed_args(), &raw);
    let raw = raw.to_str().unwrap();
    for k in ["1", "2"] {
        let w = dir.join(format!("w{k}"));
        dugite(&[
            "conway",
            "transaction",
            "witness",
            "--tx-body-file",
            raw,
            "--signing-key-file",
            &format!("pay{k}.skey"),
            "--out-file",
            w.to_str().unwrap(),
        ]);
    }
    let (w1, w2) = (dir.join("w1"), dir.join("w2"));
    let tx = dir.join("tx.signed");
    dugite(&[
        "conway",
        "transaction",
        "assemble",
        "--tx-body-file",
        raw,
        "--witness-file",
        w2.to_str().unwrap(),
        "--witness-file",
        w1.to_str().unwrap(),
        "--witness-file",
        w2.to_str().unwrap(),
        "--out-file",
        tx.to_str().unwrap(),
    ]);
    assert_hex_eq("assembled tx", &cbor_hex(&tx), &golden("mixed-signed.tx"));
}

/// `sign` without a signing key and `assemble` without a witness file write an
/// empty witness set, `a0`, as cardano-cli does (checked with 11.0.0.0): never
/// `{0: []}`, which does not decode in Conway.
#[test]
fn without_witnesses_the_witness_set_is_empty() {
    let dir = scratch("unsigned");
    let raw = dir.join("tx.raw");
    build_raw(&["conway"], &mixed_args(), &raw);
    let raw = raw.to_str().unwrap();
    for verb in ["sign", "assemble"] {
        let tx = dir.join(verb);
        dugite(&[
            "conway",
            "transaction",
            verb,
            "--tx-body-file",
            raw,
            "--out-file",
            tx.to_str().unwrap(),
        ]);
        let tx = cbor_hex(&tx);
        assert_eq!(tx_part(&tx, 1), "a0", "{verb}");
        dugite_serialization::decode_transaction(6, &hex::decode(&tx).unwrap())
            .unwrap_or_else(|e| panic!("{verb}: {e}"));
    }
}

/// Proposal procedures with a duplicate, given in an order that is not the
/// ascending one (p2's bytes sort first): tagged, insertion order, first
/// occurrence kept. The proposal files are cardano-cli's own
/// ("Governance proposal").
#[test]
fn proposals_are_an_ordered_set() {
    let dir = scratch("proposals");
    let a = args(&[
        "--tx-in",
        &format!("{}#0", h(1)),
        "--proposal-file",
        "p1.action",
        "--proposal-file",
        "p2.action",
        "--proposal-file",
        "p1.action",
    ]);
    let got = build_raw(&["conway"], &a, &dir.join("tx.raw"));
    assert_hex_eq("proposals", &got, &golden("proposals.body"));
}

/// 24 certificates and 24 proposals: OSets go indefinite above 23 too.
#[test]
fn certificates_and_proposals_above_23() {
    let dir = scratch("oset-24");
    let certs = golden("oset24-certs.hex");
    let props = golden("oset24-proposals.hex");
    let mut a = args(&["--tx-in", &format!("{}#0", h(1))]);
    for (n, (c, p)) in certs.lines().zip(props.lines()).enumerate() {
        let cf = dir.join(format!("c{n}"));
        let pf = dir.join(format!("p{n}"));
        std::fs::write(
            &cf,
            format!(r#"{{"type":"Certificate","description":"","cborHex":"{c}"}}"#),
        )
        .unwrap();
        std::fs::write(
            &pf,
            format!(r#"{{"type":"Governance proposal","description":"","cborHex":"{p}"}}"#),
        )
        .unwrap();
        a.extend([
            "--certificate-file".to_string(),
            cf.to_str().unwrap().to_string(),
            "--proposal-file".to_string(),
            pf.to_str().unwrap().to_string(),
        ]);
    }
    let got = build_raw(&["conway"], &a, &dir.join("tx.raw"));
    assert_hex_eq("24 certs and proposals", &got, &golden("oset-24.body"));
}

/// Plutus spends on inputs out of order, a script and a datum given twice.
/// Scripts per language and datums are tagged Sets ordered by hash, the
/// redeemer of each spend points at its input's position in the sorted
/// input Set, and the witness-set keys come in the ledger's order 0, 3, 6,
/// 7, 4, 5.
///
/// The whole body is compared, key 11 (script integrity hash) included: it
/// covers the V1, V2 and V3 language views of `pp.json`.
#[test]
fn plutus_witnesses_match_cardano_cli() {
    let dir = scratch("plutus");
    let mut a = Vec::new();
    // cardano-cli's `(steps, mem)` pairs (100,200) (300,400) (5,6) (7,8),
    // written as dugite-cli's `mem,steps`.
    for (n, script, datum, units) in [
        (5, "s2.plutus", "d1.json", "200,100"),
        (3, "s1.plutus", "d2.json", "400,300"),
        (4, "s2.plutus", "d1.json", "6,5"),
        (7, "s3.plutus", "d2.json", "8,7"),
    ] {
        a.extend(["--tx-in".to_string(), format!("{}#0", h(n))]);
        a.extend(args(&[
            "--tx-in-script-file",
            script,
            "--tx-in-datum-file",
            datum,
            "--tx-in-redeemer-file",
            "r1.json",
            "--tx-in-execution-units",
            units,
        ]));
    }
    a.extend(args(&[
        "--tx-in-collateral",
        &format!("{}#0", h(9)),
        "--protocol-params-file",
        "pp.json",
    ]));
    let raw = dir.join("tx.raw");
    let body = build_raw(&["conway"], &a, &raw);
    assert_hex_eq("plutus body", &body, &golden("plutus.body"));

    let signed = dir.join("tx.signed");
    dugite(&[
        "conway",
        "transaction",
        "sign",
        "--tx-body-file",
        raw.to_str().unwrap(),
        "--signing-key-file",
        "pay1.skey",
        "--out-file",
        signed.to_str().unwrap(),
    ]);
    let ws = tx_part(&cbor_hex(&signed), 1);
    let want: Vec<(u32, String)> = map_entries(&golden("plutus.ws"));
    let mut want_keys: Vec<u32> = vec![0];
    want_keys.extend(want.iter().map(|(k, _)| *k));
    let got = map_entries(&ws);
    assert_eq!(
        got.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
        want_keys,
        "witness-set key order"
    );
    assert_eq!(
        &got[1..],
        &want[..],
        "Plutus witnesses differ from cardano-cli 11.7.0.0"
    );
}

/// One Plutus spend per language: key 11 hashes that language's view alone.
/// PlutusV1 uses the legacy form (double-serialised key, the cost model an
/// indefinite list inside a byte string), V2 and V3 the plain tag with a
/// definite list (`Alonzo/PParams.hs` `getLanguageView`, L554-571).
fn single_language_spend(n: u32) -> Vec<String> {
    args(&[
        "--tx-in",
        &format!("{}#0", h(5)),
        "--tx-in-script-file",
        &format!("s{n}.plutus"),
        "--tx-in-datum-file",
        "d1.json",
        "--tx-in-redeemer-file",
        "r1.json",
        "--tx-in-execution-units",
        // cardano-cli's `(steps,mem)` (100,200), as dugite-cli's `mem,steps`.
        "200,100",
        "--tx-in-collateral",
        &format!("{}#0", h(9)),
    ])
}

#[test]
fn plutus_v1_script_integrity_hash_matches_cardano_cli() {
    let dir = scratch("plutus-v1");
    let mut a = single_language_spend(1);
    a.extend(args(&["--protocol-params-file", "pp.json"]));
    let got = build_raw(&["conway"], &a, &dir.join("tx.raw"));
    assert_hex_eq("PlutusV1 spend", &got, &golden("plutus-v1.body"));
}

#[test]
fn plutus_v2_script_integrity_hash_matches_cardano_cli() {
    let dir = scratch("plutus-v2");
    let mut a = single_language_spend(2);
    a.extend(args(&["--protocol-params-file", "pp.json"]));
    let got = build_raw(&["conway"], &a, &dir.join("tx.raw"));
    assert_hex_eq("PlutusV2 spend", &got, &golden("plutus-v2.body"));
}

#[test]
fn plutus_v3_script_integrity_hash_matches_cardano_cli() {
    let dir = scratch("plutus-v3");
    let mut a = single_language_spend(3);
    a.extend(args(&["--protocol-params-file", "pp.json"]));
    let got = build_raw(&["conway"], &a, &dir.join("tx.raw"));
    assert_hex_eq("PlutusV3 spend", &got, &golden("plutus-v3.body"));
}

/// cardano-cli 11.7 refuses a Plutus transaction without protocol
/// parameters ("Transaction uses Plutus scripts but no protocol parameters
/// were provided"); an empty language view would hash to a value no node
/// accepts. dugite-cli must refuse too, not write a body.
#[test]
fn plutus_spend_without_protocol_params_is_refused() {
    let dir = scratch("plutus-no-pp");
    let out = dir.join("tx.raw");
    let mut a: Vec<&str> = vec!["conway", "transaction", "build-raw"];
    let spend = single_language_spend(2);
    a.extend(spend.iter().map(String::as_str));
    a.extend(["--tx-out", TX_OUT, "--fee", "200000"]);
    a.extend(["--out-file", out.to_str().unwrap()]);
    let o = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .current_dir(golden_dir())
        .args(&a)
        .output()
        .expect("run dugite-cli");
    assert!(!o.status.success(), "must fail without protocol parameters");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("no protocol parameters were provided"),
        "stderr: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!out.exists(), "no body may be written");
}

/// The cost models of the files that `query protocol-parameters` writes. cardano-cli 11.7.0.0
/// computed the hashes from the same lists: from `conway.json` itself, which also holds a
/// language it doesn't know, and from that file with the `costModels` of the two others, which it
/// doesn't read as they are.
#[test]
fn a_queried_parameter_file_gives_cardano_clis_script_integrity_hash() {
    let recorded: [(&str, &[&str]); 3] = [
        (
            "alonzo",
            &["7fc1fd8ee7644d8c51fcd04178e102f89efa5228948e9f7235ca465cc8da5c79"],
        ),
        (
            "babbage",
            &[
                "7fc1fd8ee7644d8c51fcd04178e102f89efa5228948e9f7235ca465cc8da5c79",
                "b09faa53627ecccb9579d6a0c9d0fd467f85f5e3825710c5b90c02b4701b3302",
            ],
        ),
        (
            "conway",
            &[
                "5a474ab536df7cd041a8c0cf9a1da13cf8a385c33deac202639fa7d548d714dd",
                "2f1b5abfd7165a6c5baeee8566d2d01788cacfcfb8455da7c78d34d0c77b4ef6",
                "77ffa7333fb3b22f1324c2807692bf164569da945a5d2216152158a299200975",
            ],
        ),
    ];
    let dir = scratch("queried-pparams");
    for (era, hashes) in recorded {
        let params = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/n2c_pparams_replies/{era}.json"));
        for (n, expected) in (1..).zip(hashes) {
            let mut a = single_language_spend(n);
            a.extend(args(&["--protocol-params-file", params.to_str().unwrap()]));
            let body = build_raw(&["conway"], &a, &dir.join("tx.raw"));
            let hash = map_entries(&body)
                .into_iter()
                .find(|(key, _)| *key == 11)
                .map(|(_, value)| value);
            assert_eq!(hash, Some(format!("5820{expected}")), "{era}, PlutusV{n}");
        }
    }
}
