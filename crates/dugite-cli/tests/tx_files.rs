//! The files of `transaction build-raw`, `sign`, `witness` and `assemble` against those that
//! cardano-cli 11.7.0.0 wrote for the same commands: `fixtures/tx_files/cardano-cli-11.7.json`.

use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Output};

const PARAMS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/golden/tx-set-encoding/pp.json"
);

/// The recording, with its files in a new folder.
fn recorded() -> (tempfile::TempDir, Value) {
    let text = include_str!("fixtures/tx_files/cardano-cli-11.7.json");
    let recorded: Value = serde_json::from_str(text).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), content.to_string()).unwrap();
    }
    (dir, recorded)
}

fn dugite(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

/// What `transaction <command>` writes to `out`, or its error.
fn run(dir: &Path, command: &str, args: &Value, out: &str) -> Result<Value, String> {
    let args = args.as_array().unwrap().iter();
    let args = args.map(|arg| match arg.as_str().unwrap() {
        "PARAMS" => PARAMS,
        arg => arg,
    });
    let mut line = vec!["transaction", command];
    line.extend(args);
    line.extend(["--out-file", out]);
    let output = dugite(dir, &line);
    if !output.status.success() {
        assert!(!dir.join(out).exists(), "{line:?}");
        return Err(String::from_utf8(output.stderr).unwrap());
    }
    Ok(serde_json::from_slice(&std::fs::read(dir.join(out)).unwrap()).unwrap())
}

/// Writes the transactions of `builds` as dugite-cli builds them.
fn build(dir: &Path, recorded: &Value) {
    for case in recorded["builds"].as_array().unwrap() {
        let out = format!("tx-{}", case["name"].as_str().unwrap());
        let built = run(dir, "build-raw", &case["args"], &out);
        assert_eq!(built.as_ref(), Ok(&case["file"]), "{}", case["name"]);
    }
}

/// Each step reads what dugite-cli wrote in the steps before.
#[test]
fn every_file_is_that_of_cardano_cli() {
    let (dir, recorded) = recorded();
    assert_eq!(recorded["builds"].as_array().unwrap().len(), 4);
    build(dir.path(), &recorded);
    let steps = recorded["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 31);
    let mut wrong = Vec::new();
    for step in steps {
        let command = step["command"].as_str().unwrap();
        let ours = run(
            dir.path(),
            command,
            &step["args"],
            step["out"].as_str().unwrap(),
        );
        if ours.as_ref().ok() != Some(&step["file"]).filter(|file| !file.is_null()) {
            wrong.push(format!(
                "{}: {ours:?}\n  not {}",
                step["name"], step["file"]
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The same command lines are taken, and give the same transaction.
#[test]
fn numbers_and_vote_files_are_taken_as_in_cardano_cli() {
    // cardano-cli takes a fee above 64 bits, and the slot in Haskell's hexadecimal notation.
    const REFUSED_BY_US: [&str; 2] = ["fee '18446744073709551616'", "hereafter '0x5'"];
    let (dir, recorded) = recorded();
    let cases = recorded["arguments"].as_array().unwrap();
    assert_eq!(cases.len(), 39);
    let mut wrong = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let name = case["name"].as_str().unwrap();
        let ours = run(
            dir.path(),
            "build-raw",
            &case["args"],
            &format!("out{index}"),
        );
        let same = match &ours {
            Ok(file) => file["cborHex"] == case["tx"],
            Err(_) => case["tx"].is_null() || REFUSED_BY_US.contains(&name),
        };
        if !same {
            wrong.push(format!("{name}: {ours:?}\n  not {}", case["tx"]));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// cardano-cli refuses it for the minting script, which then belongs to no policy.
#[test]
fn a_mint_of_nothing_is_refused() {
    let (dir, recorded) = recorded();
    let plain = recorded["builds"][0]["args"].as_array().unwrap();
    let mint = |quantities: &[&str]| {
        let mut args = plain.clone();
        for quantity in quantities {
            args.push(json!("--mint"));
            args.push(json!(format!("{}.{quantity}", "71".repeat(28))));
        }
        run(dir.path(), "build-raw", &json!(args), "mint")
    };
    for nothing in [&["41+0"][..], &["41+1", "41-1"], &["41+0", "42+0"]] {
        let error = mint(nothing).unwrap_err();
        assert!(error.contains("adds up to 0"), "{nothing:?}: {error}");
    }
}

/// A transaction that an earlier version built, and that waits for its signatures.
#[test]
fn the_body_files_of_earlier_versions_are_signed() {
    let (dir, recorded) = recorded();
    let name = "two-scripts-metadata";
    let builds = recorded["builds"].as_array().unwrap();
    let build = builds.iter().find(|case| case["name"] == name).unwrap();
    let tx = hex::decode(build["file"]["cborHex"].as_str().unwrap()).unwrap();
    let mut decoder = minicbor::Decoder::new(&tx);
    assert_eq!(decoder.array().unwrap(), Some(4));
    let parts = [(); 4].map(|()| {
        let start = decoder.position();
        decoder.skip().unwrap();
        hex::encode(&tx[start..decoder.position()])
    });
    let older = json!({
        "type": "TxBodyConway",
        "description": "Transaction Body",
        "cborHex": parts[0],
        "plutusWitnessesCborHex": parts[1],
        "auxiliaryDataCborHex": parts[3],
    });
    std::fs::write(dir.path().join(format!("tx-{name}")), older.to_string()).unwrap();
    let steps = recorded["steps"].as_array().unwrap();
    let sign = steps
        .iter()
        .find(|step| step["name"] == format!("sign-{name}"));
    let sign = sign.unwrap();
    let signed = run(dir.path(), "sign", &sign["args"], "signed");
    assert_eq!(signed.as_ref(), Ok(&sign["file"]));
}

/// `--tx-body-file` used to be only a body.
#[test]
fn a_built_transaction_can_be_viewed_with_either_option() {
    let (dir, recorded) = recorded();
    build(dir.path(), &recorded);
    let view = |option: &str| {
        let line = ["debug", "transaction", "view", option, "tx-metadata"];
        let output = dugite(dir.path(), &line);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{option}: {error}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let transaction = view("--tx-file");
    assert_eq!(transaction["fee"], "5 Lovelace");
    let mut unsigned = transaction.clone();
    unsigned
        .as_object_mut()
        .unwrap()
        .remove("witnesses")
        .unwrap();
    assert_eq!(view("--tx-body-file"), unsigned);
}

/// `debug transaction view` makes a whole transaction of a body file of an earlier version.
#[test]
fn the_body_files_of_earlier_versions_can_be_viewed() {
    let (dir, recorded) = recorded();
    let whole = recorded["builds"][0]["file"]["cborHex"].as_str().unwrap();
    let body = whole[2..].strip_suffix("a0f5f6").unwrap();
    let view = |kind: &str, cbor: &str| {
        write_file(dir.path(), kind, cbor);
        let line = ["debug", "transaction", "view", "--tx-body-file", "x"];
        let output = dugite(dir.path(), &line);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{kind}: {error}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let transaction = view("TxBodyConway", body);
    assert_eq!(transaction["era"], "Conway");
    assert_eq!(transaction, view("Tx ConwayEra", whole));
}

fn write_file(dir: &Path, kind: &str, cbor: &str) {
    let file = json!({"type": kind, "description": "", "cborHex": cbor});
    std::fs::write(dir.join("x"), file.to_string()).unwrap();
}

/// Empty sets, and scripts and signatures given twice.
#[test]
fn a_witness_set_is_read_as_in_cardano_cli() {
    let (dir, recorded) = recorded();
    let plain = recorded["builds"][0]["file"]["cborHex"].as_str().unwrap();
    let body = plain.strip_suffix("a0f5f6").unwrap();
    let cases = recorded["witness_sets"].as_array().unwrap();
    assert_eq!(cases.len(), 50);
    let mut wrong = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let witnesses = case["witnesses"].as_str().unwrap();
        write_file(
            dir.path(),
            "Tx ConwayEra",
            &format!("{body}{witnesses}f5f6"),
        );
        let args = json!(["--tx-file", "x", "--signing-key-file", "key1"]);
        let ours = run(dir.path(), "sign", &args, &format!("signed{index}"));
        if ours.as_ref().ok().map(|file| &file["cborHex"])
            != Some(&case["signed"]).filter(|signed| !signed.is_null())
        {
            wrong.push(format!(
                "{}: {ours:?}\n  not {}",
                case["name"], case["signed"]
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A body file with a whole transaction in it had the hash of the whole transaction as its id.
#[test]
fn a_transaction_id_is_that_of_cardano_cli_or_an_error() {
    let (dir, recorded) = recorded();
    let cases = recorded["txids"].as_array().unwrap();
    assert_eq!(cases.len(), 16);
    let plain = cases[0]["txid"].as_str().unwrap();
    for case in cases {
        let kind = case["type"].as_str().unwrap();
        let cbor = case["cborHex"].as_str().unwrap();
        write_file(dir.path(), kind, cbor);
        let expected = match kind {
            // dugite-cli itself wrote such files, cardano-cli doesn't read them.
            "TxBodyConway" if cbor.starts_with("a3") => Some(plain),
            // cardano-cli reads them, no command of dugite-cli does.
            "Tx DijkstraEra" => None,
            _ => case["txid"].as_str(),
        };
        for option in ["--tx-file", "--tx-body-file"] {
            let output = dugite(
                dir.path(),
                &["transaction", "txid", option, "x", "--output-text"],
            );
            let printed = String::from_utf8(output.stdout).unwrap();
            let ours = output.status.success().then(|| printed.trim_end());
            assert_eq!(ours, expected, "{kind} {}", &cbor[..4]);
            assert!(ours.is_some() || printed.is_empty(), "{kind}: {printed}");
        }
    }
}

/// cardano-cli 12.0.0.0 and 11.7.0.0 print this for `transaction txid`, YAML with an empty line.
#[test]
fn a_transaction_id_is_printed_as_by_cardano_cli() {
    let (dir, recorded) = recorded();
    let case = &recorded["txids"][0];
    let [kind, cbor, id] = ["type", "cborHex", "txid"].map(|field| case[field].as_str().unwrap());
    write_file(dir.path(), kind, cbor);
    let json = format!("{{\n    \"txhash\": \"{id}\"\n}}\n");
    for (format, expected) in [
        (&[][..], json.clone()),
        (&["--output-json"], json),
        (&["--output-text"], format!("{id}\n")),
        (&["--output-yaml"], format!("txhash: {id}\n\n")),
    ] {
        let line = [&["transaction", "txid", "--tx-file", "x"], format].concat();
        let output = dugite(dir.path(), &line);
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
    let two = "transaction txid --tx-file x --output-text --output-yaml";
    let two: Vec<&str> = two.split(' ').collect();
    assert!(!dugite(dir.path(), &two).status.success());
}

/// All commands that read a transaction take the same files: `submit` used to send what was in
/// `cborHex`, whatever it was, and `view` to print a hash of it.
#[test]
fn a_file_that_is_no_conway_transaction_is_refused_by_every_command() {
    let (dir, recorded) = recorded();
    let plain = recorded["builds"][0]["file"]["cborHex"].as_str().unwrap();
    let file = |kind: Value, cbor: Value| {
        let mut file = json!({"description": "", "type": kind, "cborHex": cbor});
        file.as_object_mut()
            .unwrap()
            .retain(|_, value| !value.is_null());
        file
    };
    let conway = || json!("Tx ConwayEra");
    let witness = format!("825820{}5840{}", "11".repeat(32), "22".repeat(64));
    // cardano-cli 11.7.0.0 refuses each of them.
    for (name, file) in [
        ("no type", file(Value::Null, json!(plain))),
        ("no cborHex", file(conway(), Value::Null)),
        ("empty", file(conway(), json!(""))),
        ("trailing", file(conway(), json!(format!("{plain}00")))),
        (
            "witness",
            file(json!("TxWitness ConwayEra"), json!(witness)),
        ),
        ("not hex", file(conway(), json!("zz"))),
        ("Shelley", file(json!("Tx ShelleyEra"), json!(plain))),
        ("another type", file(json!("Foo"), json!(plain))),
    ] {
        std::fs::write(dir.path().join("x"), file.to_string()).unwrap();
        for line in [
            &["transaction", "txid", "--tx-file", "x"][..],
            &["transaction", "view", "--tx-file", "x"],
            &["debug", "transaction", "view", "--tx-file", "x"],
            &["debug", "transaction", "view", "--tx-body-file", "x"],
            &[
                "transaction",
                "submit",
                "--tx-file",
                "x",
                "--testnet-magic",
                "1",
                "--socket-path",
                "no-node",
            ],
        ] {
            let output = dugite(dir.path(), line);
            let error = String::from_utf8(output.stderr).unwrap();
            assert!(!output.status.success(), "{name}: {line:?}");
            assert!(output.stdout.is_empty(), "{name}: {line:?}");
            assert!(!error.contains("Cannot connect"), "{name}: {error}");
        }
    }
}

/// `submit` gets as far as the node with a transaction, and not with only its body.
#[test]
fn only_a_whole_transaction_is_submitted() {
    let (dir, recorded) = recorded();
    let plain = recorded["builds"][0]["file"]["cborHex"].as_str().unwrap();
    let body = plain[2..].strip_suffix("a0f5f6").unwrap();
    for (kind, cbor, expected) in [
        ("Tx ConwayEra", plain, "Cannot connect to node socket"),
        (
            "Witnessed Tx ConwayEra",
            plain,
            "Cannot connect to node socket",
        ),
        ("TxBodyConway", body, "sign it first"),
    ] {
        write_file(dir.path(), kind, cbor);
        let line = ["transaction", "submit", "--tx-file", "x"];
        let line = [&line[..], &["--testnet-magic", "1"]].concat();
        let line = [&line[..], &["--socket-path", "no-node"]].concat();
        let output = dugite(dir.path(), &line);
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{kind}");
        assert!(error.contains(expected), "{kind}: {error}");
    }
}

/// Nothing but the hash was printed of a transaction whose inputs have the set's tag, as
/// cardano-cli and dugite-cli write them.
#[test]
fn view_prints_what_is_in_the_transaction() {
    let (dir, recorded) = recorded();
    build(dir.path(), &recorded);
    let output = dugite(
        dir.path(),
        &["transaction", "view", "--tx-file", "tx-script"],
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{error}");
    let printed = String::from_utf8(output.stdout).unwrap();
    let txid = dugite(
        dir.path(),
        &[
            "transaction",
            "txid",
            "--tx-file",
            "tx-script",
            "--output-text",
        ],
    );
    let txid = String::from_utf8(txid.stdout).unwrap();
    for line in [
        "Type: Tx ConwayEra".to_owned(),
        format!("Transaction hash: {}", txid.trim_end()),
        format!("Inputs (1):\n  {}#0", "33".repeat(32)),
        "Outputs (1):\n  [0] 1000000 lovelace (1.000000 ADA)\n      addr: addr_test1".to_owned(),
        "Fee: 5 lovelace".to_owned(),
        format!("Collateral inputs (1):\n  {}#0", "44".repeat(32)),
    ] {
        assert!(printed.contains(&line), "no {line:?} in\n{printed}");
    }
}

/// A float has not the digits for this output and this fee.
#[test]
fn view_prints_every_lovelace() {
    let (dir, _) = recorded();
    let body = format!(
        "a30081825820{}00018182581d60{}1b009fdf42f6e48001021b009fdf42f6e48003",
        "33".repeat(32),
        "71".repeat(28)
    );
    write_file(dir.path(), "Tx ConwayEra", &format!("84{body}a0f5f6"));
    let output = dugite(dir.path(), &["transaction", "view", "--tx-file", "x"]);
    let printed = String::from_utf8(output.stdout).unwrap();
    for line in [
        "[0] 45000000000000001 lovelace (45000000000.000001 ADA)",
        "Fee: 45000000000000003 lovelace (45000000000.000003 ADA)",
    ] {
        assert!(printed.contains(line), "no {line:?} in\n{printed}");
    }
}

/// cardano-cli 11.7.0.0 shows a Dijkstra transaction, and says of the earlier eras that they are no
/// longer supported.
#[test]
fn debug_view_shows_conway_and_dijkstra_only() {
    let (dir, _) = recorded();
    // One input, one output of 1000000 to an enterprise address, a fee of 5
    let body = format!(
        "a40081825820{}00018182581d60{}1a000f424002050309",
        "33".repeat(32),
        "71".repeat(28)
    );
    let view = |kind: &str, cbor: &str| {
        write_file(dir.path(), kind, cbor);
        dugite(
            dir.path(),
            &["debug", "transaction", "view", "--tx-file", "x"],
        )
    };
    let three = format!("83{body}a0f6");
    let four = format!("84{body}a0f5f6");
    for (kind, cbor, era) in [
        ("Tx ConwayEra", &four, "Conway"),
        ("Tx ConwayEra", &three, "Conway"),
        ("Tx DijkstraEra", &three, "Dijkstra"),
    ] {
        let output = view(kind, cbor);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{kind}: {error}");
        let tx: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(tx["era"], era);
        assert_eq!(tx["fee"], "5 Lovelace", "{kind}");
        for cbor in [&format!("{cbor}00"), &body] {
            assert!(!view(kind, cbor).status.success(), "{kind}: {cbor}");
        }
    }
    for (kind, cbor) in [
        ("TxSignedShelley", &three),
        ("Tx AllegraEra", &three),
        ("Tx MaryEra", &three),
        ("Tx AlonzoEra", &four),
        ("Tx BabbageEra", &four),
    ] {
        let output = view(kind, cbor);
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{kind}");
        assert!(error.contains("no longer supported"), "{kind}: {error}");
    }
}

/// cardano-cli 11.7.0.0 `transaction assemble` takes and refuses the same files.
#[test]
fn only_a_conway_witness_is_a_witness() {
    let (dir, recorded) = recorded();
    build(dir.path(), &recorded);
    let args = json!(["--tx-body-file", "tx-plain", "--signing-key-file", "key1"]);
    let witness = run(dir.path(), "witness", &args, "w").unwrap();
    let witness = witness["cborHex"].as_str().unwrap();
    let assemble = |kind: &str, cbor: &str| {
        write_file(dir.path(), kind, cbor);
        let args = json!(["--tx-body-file", "tx-plain", "--witness-file", "x"]);
        run(dir.path(), "assemble", &args, "assembled")
    };
    let conway = "TxWitness ConwayEra";
    let assembled = assemble(conway, witness).unwrap();
    std::fs::remove_file(dir.path().join("assembled")).unwrap();
    let with_its_kind = assemble(conway, &format!("8200{witness}")).unwrap();
    assert_eq!(assembled, with_its_kind);
    std::fs::remove_file(dir.path().join("assembled")).unwrap();
    for (kind, cbor) in [
        ("TxWitness ShelleyEra", witness),
        ("TxWitness BabbageEra", witness),
        ("TxWitness DijkstraEra", witness),
        ("TxWitnessShelley", witness),
        ("Tx ConwayEra", witness),
        ("", witness),
        (conway, format!("{witness}00").as_str()),
        (conway, format!("8202{witness}").as_str()),
        (conway, ""),
    ] {
        let error = assemble(kind, cbor).unwrap_err();
        assert!(error.contains("no key witness in x"), "{kind}: {error}");
        let earlier = kind == "TxWitness ShelleyEra";
        assert_eq!(error.contains("make the file again"), earlier, "{error}");
    }
    // cardano-cli takes the witness of a Byron address. dugite-cli never did.
    let error = assemble(conway, &format!("8201{witness}")).unwrap_err();
    assert!(error.contains("not supported"), "{error}");

    let untyped = json!({"description": "", "cborHex": witness}).to_string();
    std::fs::write(dir.path().join("x"), untyped).unwrap();
    let args = json!(["--tx-body-file", "tx-plain", "--witness-file", "x"]);
    run(dir.path(), "assemble", &args, "assembled").unwrap_err();
}

/// cardano-cli 11.7.0.0 takes and refuses the same files in `build-raw` and in
/// `debug certificate view`.
#[test]
fn a_certificate_file_has_the_type_of_one() {
    let (dir, recorded) = recorded();
    // The registration, with a deposit, of a stake key
    let certificate = format!("83078200581c{}1a001e8480", "41".repeat(28));
    let build = |kind: &str, cbor: &str| {
        write_file(dir.path(), kind, cbor);
        let mut args = recorded["builds"][0]["args"].as_array().unwrap().clone();
        args.extend([json!("--certificate-file"), json!("x")]);
        run(dir.path(), "build-raw", &json!(args), "built")
    };
    let view = || {
        let line = ["debug", "certificate", "view", "--certificate-file", "x"];
        dugite(dir.path(), &line).status.success()
    };
    for kind in ["Certificate", "CertificateConway", "CertificateShelley"] {
        let built = build(kind, &certificate).unwrap();
        assert!(
            built["cborHex"].as_str().unwrap().contains(&certificate),
            "{kind}"
        );
        assert!(view(), "{kind}");
        std::fs::remove_file(dir.path().join("built")).unwrap();
    }
    for (kind, cbor) in [
        ("CertificateBabbage", certificate.clone()),
        ("CertificateDijkstra", certificate.clone()),
        ("Certificate ConwayEra", certificate.clone()),
        ("Tx ConwayEra", certificate.clone()),
        ("", certificate.clone()),
        ("Certificate", format!("{certificate}00")),
        ("Certificate", String::new()),
    ] {
        build(kind, &cbor).expect_err(kind);
        assert!(!view(), "{kind}: {cbor}");
    }
    let untyped = json!({"description": "", "cborHex": certificate}).to_string();
    std::fs::write(dir.path().join("x"), untyped).unwrap();
    assert!(!view());
}
