//! The options of `governance action` and `governance vote` against those of cardano-cli 11.7.0.0 and
//! 12.0.0.0: `fixtures/governance/options.json`, which `gen_options.py` wrote there. And the names
//! that dugite-cli had before.

use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn recorded() -> Value {
    serde_json::from_str(include_str!("fixtures/governance/options.json")).unwrap()
}

fn dugite(dir: &Path, line: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(line)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn error(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// What cardano-cli 12 did in an era.
fn of_12<'a>(result: &'a Value, era: &str) -> &'a Value {
    match result.get("all") {
        Some(all) => all,
        None => &result[&format!("12 {era}")],
    }
}

/// At spaces, but `( 3 , 4 )` is one argument.
fn split(line: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut is_open = false;
    for word in line.split(' ') {
        match args.last_mut().filter(|_| is_open) {
            Some(last) => *last = format!("{last} {word}"),
            None => args.push(word.to_owned()),
        }
        is_open = (is_open || word.starts_with('(')) && !word.ends_with(')');
    }
    args
}

/// Answers every request with this text. Returns the URL.
fn serve(answer: String) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                if stream.read(&mut byte).unwrap() == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            let length = answer.len();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{answer}"
            )
            .unwrap();
        }
    });
    url
}

fn folder(recorded: &Value) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in recorded["files"].as_object().unwrap() {
        std::fs::write(dir.path().join(name), text.as_str().unwrap()).unwrap();
    }
    dir
}

/// Where dugite-cli does something else on purpose.
fn difference(line: &str) -> Option<&'static str> {
    let ends = |end: &str| line.ends_with(end);
    if ends("(1,18446744073709551616)") || ends("(9223372036854775808,1)") {
        // The ledger holds the two numbers of a budget in 63 bits: no node takes the action.
        Some("refused")
    } else if ends("--cost-model-file models-other") {
        // A model of an unknown language is left out by cardano-cli without a word.
        Some("refused")
    } else if line.contains("--add-cc-cold-verification-key cc_cold_vk1") {
        // Taken in bech32 too, as by the `governance committee` commands.
        Some("taken")
    } else {
        None
    }
}

#[test]
fn every_command_line_does_what_cardano_cli_does() {
    let recorded = recorded();
    let dir = folder(&recorded);
    let url = serve(recorded["answer"].as_str().unwrap().to_owned());
    let url_cbor = format!("{:x}{}", 0x60 | url.len(), hex::encode(&url));
    let (mut written, mut refused, mut different, mut wrong) = (0, 0, 0, Vec::new());
    for case in recorded["lines"].as_array().unwrap() {
        let args = case["args"].as_str().unwrap();
        for era in ["conway", "dijkstra"] {
            let _ = std::fs::remove_file(dir.path().join("out"));
            let mut line = vec![era.to_owned(), "governance".into()];
            line.extend(split(args).iter().map(|arg| arg.replace("URL", &url)));
            line.extend(["--out-file".into(), "out".into()]);
            let line: Vec<&str> = line.iter().map(String::as_str).collect();
            let output = dugite(dir.path(), &line);
            let ours = std::fs::read_to_string(dir.path().join("out"))
                .ok()
                .map(|file| {
                    let file: Value = serde_json::from_str(&file).unwrap();
                    let cbor = file["cborHex"].as_str().unwrap();
                    let cbor = cbor.replace(&url_cbor, "<URL>");
                    serde_json::json!([file["type"], file["description"], cbor])
                });
            assert_eq!(ours.is_some(), output.status.success(), "{args}");
            let theirs = Some(of_12(&case["written"], era)).filter(|file| !file.is_null());
            match (difference(args), &ours, theirs) {
                (Some("refused"), None, _) | (Some("taken"), Some(_), None) => different += 1,
                (None, None, None) => refused += 1,
                (None, Some(ours), Some(theirs)) if ours == theirs => {
                    assert_eq!(error(&output), "", "{args}");
                    written += 1;
                }
                _ => wrong.push(format!(
                    "{era} {args}\n{ours:?}\nnot\n{theirs:?}\n{}",
                    error(&output)
                )),
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} are wrong:\n{}",
        wrong.len(),
        wrong.join("\n\n")
    );
    let lines = recorded["lines"].as_array().unwrap().len();
    assert_eq!(written + refused + different, 2 * lines);
    assert!(written > 400 && refused > 200, "{written} {refused}");
}

/// The options in the help of a command, and whether each takes a value.
fn options_of_help(era: &str, command: &str) -> BTreeMap<String, bool> {
    let mut line = vec![era, "governance"];
    line.extend(command.split(' '));
    line.push("--help");
    let output = dugite(Path::new("."), &line);
    assert!(output.status.success(), "{line:?}: {}", error(&output));
    let help = String::from_utf8(output.stdout).unwrap();
    help.lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let option = line.strip_prefix("-h, ").unwrap_or(line);
            let mut words = option.split_whitespace();
            let name = words.next().filter(|name| name.starts_with("--"))?;
            let has_value = words.next().is_some_and(|value| value.starts_with('<'));
            Some((name.to_owned(), has_value))
        })
        .filter(|(name, _)| name != "--help")
        .collect()
}

#[test]
fn the_help_has_the_options_of_cardano_cli() {
    let recorded = recorded();
    let commands = recorded["help"].as_object().unwrap();
    assert_eq!(commands.len(), 10);
    for (command, recorded) in commands {
        for era in ["conway", "dijkstra"] {
            // The help is the same in both eras: Dijkstra's parameters say that they are.
            let theirs: BTreeMap<String, bool> = of_12(recorded, "dijkstra")
                .as_object()
                .unwrap()
                .iter()
                .map(|(name, value)| (name.clone(), value != ""))
                .collect();
            assert_eq!(options_of_help(era, command), theirs, "{era} {command}");
        }
        // 11.7 has these too, but for the option that 12 has given another name.
        for era in ["conway", "dijkstra"] {
            let of_11 = recorded
                .get("all")
                .unwrap_or(&recorded[&format!("11.7 {era}")]);
            let missing: Vec<&String> = of_11
                .as_object()
                .unwrap()
                .keys()
                .filter(|name| !options_of_help(era, command).contains_key(*name))
                .collect();
            let is_renamed = command.ends_with("parameters-update") && era == "dijkstra";
            let renamed = "--ref-inputs-cost-per-multi-asset-policy";
            assert_eq!(missing, vec![renamed; is_renamed.into()], "{command}");
        }
    }
}

/// Each old name does the same as the new one, and one line on stderr says so.
#[test]
fn the_old_names_still_work() {
    let dir = folder(&recorded());
    std::fs::write(dir.path().join("changes"), r#"{"maxTxSize": 7}"#).unwrap();
    let hash = "ab".repeat(32);
    let key = "5a".repeat(28);
    let test = "stake_test1upd95kj6tfd95kj6tfd95kj6tfd95kj6tfd95kj6tfd95ksyfgt75";
    let main = "stake1u9d95kj6tfd95kj6tfd95kj6tfd95kj6tfd95kj6tfd95ksrrzf6f";
    let anchor = format!("--anchor-url http://a --anchor-data-hash {hash}");
    let old = format!("{anchor} --deposit 7 --return-addr {test}");
    let new = format!(
        "{anchor} --testnet --governance-action-deposit 7 --deposit-return-stake-address {test}"
    );
    let action = format!("--governance-action-tx-id {hash} --governance-action-index 3");
    let vote = format!("vote create {action} --drep-key-hash {key}");
    let fork = "--protocol-major-version 11 --protocol-minor-version 0";
    let update = "action create-protocol-parameters-update";
    let member = "--add-cc-cold-verification-key-hash";
    let receiver = "--funds-receiving-stake-verification-key-file stake --transfer 5";
    let committee = format!("update-committee --threshold 1/2 {member}");
    for (old, new, names) in [
        (
            format!("action create-info {old}"),
            format!("action create-info {new}"),
            vec!["--deposit (now", "--return-addr (now", "--testnet"],
        ),
        (
            format!("action create-info {anchor} --deposit 7 --return-addr {main}"),
            format!(
                "action create-info {anchor} --mainnet --governance-action-deposit 7 \
                 --deposit-return-stake-address {main}"
            ),
            vec!["--mainnet"],
        ),
        (
            format!("action create-treasury-withdrawal {receiver} {old}"),
            format!("action create-treasury-withdrawal {receiver} {new}"),
            vec!["--deposit (now"],
        ),
        (
            format!("action create-hard-fork-initiation {fork} {old}"),
            format!("action create-hardfork {fork} {new}"),
            vec!["create-hard-fork-initiation (now create-hardfork)"],
        ),
        (
            format!("{update} --protocol-parameters-update changes {new}"),
            format!("{update} --max-tx-size 7 {new}"),
            vec!["--protocol-parameters-update (now an option for each parameter)"],
        ),
        (
            format!("action create-{committee} {key},5 {member} {hash},6 {new}")
                .replace(&hash[..64], &"11".repeat(28))
                .replace(
                    &format!("--anchor-data-hash {}", "11".repeat(28)),
                    &format!("--anchor-data-hash {hash}"),
                ),
            format!(
                "action {committee} {key} --epoch 5 {member} {} --epoch 6 {new}",
                "11".repeat(28)
            ),
            vec![
                "create-update-committee (now update-committee)",
                "HASH --epoch EPOCH",
            ],
        ),
        (
            format!("{vote} --vote yes"),
            format!("{vote} --yes"),
            vec!["--vote yes (now --yes)"],
        ),
        (
            format!("{vote} --vote NO"),
            format!("{vote} --no"),
            vec!["--vote no (now --no)"],
        ),
        (
            format!("{vote} --vote abstain"),
            format!("{vote} --abstain"),
            vec!["--vote abstain (now --abstain)"],
        ),
    ] {
        let written = |line: &str| {
            let mut args = vec!["governance"];
            args.extend(line.split(' '));
            args.extend(["--out-file", "out"]);
            let output = dugite(dir.path(), &args);
            assert!(output.status.success(), "{line}: {}", error(&output));
            let file = std::fs::read_to_string(dir.path().join("out")).unwrap();
            (file, error(&output))
        };
        let (old_file, notice) = written(&old);
        assert_eq!(notice.lines().count(), 1, "{old}: {notice}");
        for name in names {
            assert!(notice.contains(name), "{old}: {notice}");
        }
        assert_eq!(written(&new), (old_file, String::new()), "{old}");
    }
    let line = ["governance", "action", "hash-anchor-data", "--file-binary"];
    let output = dugite(dir.path(), &[&line[..], &["changes"]].concat());
    assert_eq!(output.stdout.len(), 65);
    assert!(error(&output).contains("(now hash anchor-data)"));
}

/// Two of a kind, or an old and a new name for one thing, are refused.
#[test]
fn an_old_and_a_new_name_together_are_refused() {
    let dir = folder(&recorded());
    std::fs::write(dir.path().join("changes"), r#"{"maxTxSize": 7}"#).unwrap();
    let hash = "ab".repeat(32);
    let test = "stake_test1upd95kj6tfd95kj6tfd95kj6tfd95kj6tfd95kj6tfd95ksyfgt75";
    let new = format!(
        "--anchor-url http://a --anchor-data-hash {hash} --testnet --governance-action-deposit 7 \
         --deposit-return-stake-address {test} --out-file out"
    );
    let vote = format!(
        "vote create --governance-action-tx-id {hash} --governance-action-index 3 \
         --drep-verification-key-file drep --out-file out"
    );
    let update = "action create-protocol-parameters-update --protocol-parameters-update changes";
    for line in [
        format!("action create-info {new} --deposit 7"),
        format!("action create-info {new} --return-addr {test}"),
        format!("{update} --max-tx-size 7 {new}"),
        format!("{vote} --yes --vote yes"),
        format!("{vote} --vote maybe"),
    ] {
        let mut args = vec!["governance"];
        args.extend(line.split(' '));
        assert!(!dugite(dir.path(), &args).status.success(), "{line}");
        assert!(!dir.path().join("out").exists(), "{line}");
    }
}

/// `--cold-verification-key-file -`, as the help of cardano-cli says.
#[test]
#[cfg(unix)]
fn the_key_of_a_pool_comes_from_standard_input() {
    let recorded = recorded();
    let dir = folder(&recorded);
    let action = format!(
        "governance vote create --yes --governance-action-tx-id {} --governance-action-index 0",
        "cd".repeat(32)
    );
    let file = |key: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
            .args(action.split(' '))
            .args(["--cold-verification-key-file", key, "--out-file", "out"])
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pool = recorded["files"]["pool"].as_str().unwrap();
        // The command that has a file does not read this.
        let _ = child.stdin.take().unwrap().write_all(pool.as_bytes());
        assert!(child.wait().unwrap().success(), "{key}");
        std::fs::read_to_string(dir.path().join("out")).unwrap()
    };
    assert_eq!(file("-"), file("pool"));
}

/// `ipfs://` goes to the gateway of `IPFS_GATEWAY_URI`, as in cardano-cli.
#[test]
fn an_ipfs_url_is_read_through_the_gateway() {
    let url = serve("anchor\n".into());
    let line = ["hash", "anchor-data", "--url", "ipfs://bafy1234/a.json"];
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(line)
        .env("IPFS_GATEWAY_URI", url)
        .output()
        .unwrap();
    let hash = "1b070abc2d5b140efc31b744278944d5adb934f43a7fc56b842253fa3e1714d3";
    assert_eq!(String::from_utf8(output.stdout).unwrap(), hash);
}
