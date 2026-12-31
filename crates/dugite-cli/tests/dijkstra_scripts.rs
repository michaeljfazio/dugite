//! Scripts of a Dijkstra transaction and of a sub-transaction, among them PlutusV4 scripts and
//! guards, against cardano-cli 12.0.0.0: `fixtures/dijkstra_scripts`.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

const S3: &str = "31a78786b5989dc6fd2d4ab15b297069e94106ecacceb8eb29e1b681";

fn recorded(text: &str) -> (tempfile::TempDir, Value) {
    let recorded: Value = serde_json::from_str(text).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), text.as_str().unwrap()).unwrap();
    }
    for (name, bytes) in recorded["binary_files"].as_object().unwrap() {
        let bytes = hex::decode(bytes.as_str().unwrap()).unwrap();
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    let parameters = include_str!("fixtures/dijkstra_transaction/cardano-cli-12.json");
    let parameters: Value = serde_json::from_str(parameters).unwrap();
    let parameters = parameters["files"]["pp.json"].to_string();
    std::fs::write(dir.path().join("params"), parameters).unwrap();
    (dir, recorded)
}

/// What the command printed, or its error.
fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    match output.status.success() {
        true => Ok(String::from_utf8(output.stdout).unwrap()),
        false => Err(String::from_utf8(output.stderr).unwrap()),
    }
}

/// The type and the CBOR in the file that the command wrote, or its error.
fn write(dir: &Path, command: &[&str], args: &[&str], out: &str) -> Result<[String; 2], String> {
    let path = dir.join(out);
    let _ = std::fs::remove_file(&path);
    let result = run(dir, &[command, args, &["--out-file", out]].concat());
    if let Err(error) = result {
        assert!(!path.exists(), "{args:?}");
        return Err(error);
    }
    let envelope: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    Ok(["type", "cborHex"].map(|field| envelope[field].as_str().unwrap().to_owned()))
}

/// Builds every case. All have to be byte for byte cardano-cli's, or refused by both, but for the
/// named ones. `more` looks at a transaction that is the same. Returns how many are the same and how
/// many both refuse.
fn compare(
    dir: &Path,
    recorded: &Value,
    (command, kind): (&[&str], &str),
    taken_by_us: &[&str],
    more: impl Fn(&Value),
) -> (usize, usize) {
    let (mut same, mut refused, mut differ, mut wrong) = (0, 0, 0, Vec::new());
    for case in recorded["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let args = case["args"].as_array().unwrap().iter();
        let mut args: Vec<&str> = args.map(|arg| arg.as_str().unwrap()).collect();
        if case["without_params"].is_null() {
            args.extend(["--protocol-params-file", "params"]);
        }
        let ours = write(dir, &[command, &["build-raw"]].concat(), &args, "tx");
        let theirs = case["tx"].as_str();
        if taken_by_us.contains(&name) {
            assert!(theirs.is_none() && ours.is_ok(), "{name}: {ours:?}");
            differ += 1;
            continue;
        }
        match (ours, theirs) {
            (Err(_), None) => refused += 1,
            (Ok([ours, cbor]), Some(theirs)) if cbor == theirs => {
                assert_eq!(ours, kind);
                more(case);
                same += 1;
            }
            (ours, _) => wrong.push(format!("{name}\n  ours:   {ours:?}\n  theirs: {case}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(differ, taken_by_us.len());
    (same, refused)
}

#[test]
fn a_transaction_with_scripts_and_guards_is_that_of_cardano_cli() {
    let text = include_str!("fixtures/dijkstra_scripts/transaction.json");
    let (dir, recorded) = recorded(text);
    let dir = dir.path();
    let command = ["dijkstra", "transaction"];
    let fee =
        "calculate-min-fee --tx-body-file tx --protocol-params-file params --witness-count 1 \
               --output-text";
    let fee: Vec<&str> = fee.split_whitespace().collect();
    let counts = compare(dir, &recorded, (&command, "Tx DijkstraEra"), &[], |case| {
        let printed = run(dir, &[&command[..], &fee].concat()).unwrap();
        let printed = printed.trim().strip_suffix(" Lovelace").unwrap();
        assert_eq!(printed, case["fee"].to_string(), "{}", case["name"]);
    });
    assert_eq!(counts, (83, 28));
}

/// Then signed, and in a transaction, also in one with canonical CBOR, where cardano-cli takes
/// some.
#[test]
fn a_sub_transaction_with_scripts_and_guards_is_that_of_cardano_cli() {
    let text = include_str!("fixtures/dijkstra_scripts/sub-transaction.json");
    let (dir, recorded) = recorded(text);
    let dir = dir.path();
    let command = ["dijkstra", "sub-transaction"];
    let kind = "Unwitnessed SubTx DijkstraEra";
    let counts = compare(dir, &recorded, (&command, kind), &[], |case| {
        let check = |command: &[&str], args: &[&str], out: &str| {
            let hash = write(dir, command, args, out).ok().map(|[_, cbor]| {
                dugite_primitives::hash::blake2b_256(&hex::decode(cbor).unwrap()).to_hex()
            });
            assert_eq!(
                hash.as_deref(),
                case[out].as_str(),
                "{out}: {}",
                case["name"]
            );
        };
        let sign = ["--sub-tx-file", "tx", "--signing-key-file", "skey"];
        check(&["dijkstra", "sub-transaction", "sign"], &sign, "signed");
        let input = "f".repeat(64) + "#0";
        let outer = ["--tx-in", &input, "--fee", "5"];
        let outer = [&outer[..], &["--signed-sub-tx-file", "signed"]].concat();
        let build = ["dijkstra", "transaction", "build-raw"];
        check(&build, &outer, "outer");
        let canonical = [&outer[..], &["--out-canonical-cbor"]].concat();
        check(&build, &canonical, "canonical");
    });
    assert_eq!(counts, (84, 51));
}

/// The error says what is wrong, in cardano-cli's words where dugite-cli has them.
#[test]
fn a_wrong_guard_is_named() {
    let text = include_str!("fixtures/dijkstra_scripts/sub-transaction.json");
    let (dir, _) = recorded(text);
    let run = "--guard-redeemer-file j1 --guard-execution-units (1,2)";
    let key = "5".repeat(56);
    for (command, options, message) in [
        (
            "transaction",
            format!("--guard-script-file s2 {run}"),
            "Top-level guard script s2 must be Plutus V4; found PlutusV3.".to_owned(),
        ),
        (
            "transaction",
            "--guard-script-file s3".to_owned(),
            format!("Plutus guard scriptHash-{S3} requires --guard-redeemer-*"),
        ),
        (
            "transaction",
            "--guard-script-file n1 --guard-script-file n1".to_owned(),
            "Duplicate guards: scriptHash-".to_owned(),
        ),
        (
            "transaction",
            format!("--guard-script-hash {S3}"),
            format!("--guard-script-hash {S3} belongs to no script guard"),
        ),
        (
            "sub-transaction",
            format!("--guard-script-file s2 {run}"),
            "Sub-transactions require Plutus V4 for script execution; found PlutusV3.".to_owned(),
        ),
        (
            "sub-transaction",
            format!("--guard-script-file n1 {run}"),
            "does not accept a redeemer or execution units".to_owned(),
        ),
        (
            "sub-transaction",
            format!("--guard-key-hash {key} --guard-key-hash {key}"),
            format!("Duplicate guards: keyHash-{key}"),
        ),
        (
            "sub-transaction",
            "--top-level-guard-script-file s3".to_owned(),
            "Plutus top-level guard s3 requires a datum.".to_owned(),
        ),
        (
            "sub-transaction",
            format!("--top-level-guard-key-hash {key} --top-level-guard-key-hash {key}"),
            format!("Duplicate top-level guards: keyHash-{key}"),
        ),
    ] {
        let input = "a".repeat(64) + "#0";
        let mut args = vec!["--tx-in", &input];
        args.extend(options.split(' '));
        args.extend(["--protocol-params-file", "params"]);
        if command == "transaction" {
            args.extend(["--fee", "5"]);
        }
        let command = ["dijkstra", command, "build-raw"];
        let error = write(dir.path(), &command, &args, "tx").unwrap_err();
        assert!(error.contains(&message), "{options}: {error}");
    }
}

/// cardano-cli 12 gives the hash of a PlutusV4 script in every era, but a Conway transaction can
/// neither run nor carry one.
#[test]
fn a_conway_transaction_has_no_plutus_v4() {
    let text = include_str!("fixtures/dijkstra_scripts/transaction.json");
    let (dir, _) = recorded(text);
    let dir = dir.path();
    for era in ["conway", "dijkstra"] {
        let policy = [era, "transaction", "policyid", "--script-file", "s3"];
        assert_eq!(run(dir, &policy).unwrap().trim(), S3);
    }
    let hash = ["hash", "script", "--script-file", "s3"];
    assert_eq!(run(dir, &hash).unwrap().trim(), S3);

    let input = "a".repeat(64) + "#0";
    let out = "addr_test1vp2fg770ddmqxxduasjsas39l5wwvwa04nj8ud95fde7f7guscp6v+1000000";
    let reference = "b".repeat(64) + "#1";
    let run_with = "--tx-in-redeemer-file j1 --tx-in-execution-units (1,2)";
    let v4 = "PlutusV4 is not supported in the Conway era";
    for (options, message) in [
        (format!("--tx-in-script-file s3 {run_with}"), v4),
        (
            format!(
                "--spending-tx-in-reference {reference} --spending-plutus-script-v4 \
                 --spending-reference-tx-in-redeemer-file j1 \
                 --spending-reference-tx-in-execution-units (1,2)"
            ),
            v4,
        ),
        (
            format!("--tx-out {out} --tx-out-reference-script-file s3"),
            v4,
        ),
        (
            "--guard-script-file n1".to_owned(),
            "a Conway transaction has no script guard",
        ),
    ] {
        let mut args = vec!["--tx-in", &input];
        args.extend(options.split_whitespace());
        args.extend(["--fee", "5", "--protocol-params-file", "params"]);
        let command = ["conway", "transaction", "build-raw"];
        let error = write(dir, &command, &args, "tx").unwrap_err();
        assert!(error.contains(message), "{options}: {error}");
    }
}
