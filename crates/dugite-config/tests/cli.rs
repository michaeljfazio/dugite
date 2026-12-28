//! The commands, run as an operator runs them, and what dugite-node then makes
//! of the file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use dugite_node::config::NodeConfig;

const GENESES: &str = r#""ByronGenesisFile":"b","ByronGenesisHash":"0","ShelleyGenesisFile":"s","ShelleyGenesisHash":"0","AlonzoGenesisFile":"a","AlonzoGenesisHash":"0","ConwayGenesisFile":"c","ConwayGenesisHash":"0","DijkstraGenesisFile":"d","DijkstraGenesisHash":"0""#;

/// Runs dugite-config: whether it succeeded, and its two outputs together.
fn run(args: &[&str], file: &Path) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dugite-config"));
    command.args(args);
    if args[0] != "validate" {
        command.arg("--config");
    }
    let output = command.arg(file).output().expect("dugite-config runs");
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8(text).unwrap().trim().to_string(),
    )
}

fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    fs::write(&path, text).unwrap();
    (dir, path)
}

fn shipped(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../config")
        .join(name)
}

#[test]
fn set_keeps_to_the_section_the_node_reads() {
    // Each section where the node takes it from, at either level.
    for text in [
        r#"{"Version":1,"ProtocolConfig":{GENESES},"NetworkConfig":{"PeerSharing":false,"DiffusionMode":"InitiatorOnly"},"Configuration":{}}"#,
        r#"{"Version":1,"Protocol":{GENESES},"Network":{"PeerSharing":false,"DiffusionMode":"InitiatorOnly"},"Configuration":{}}"#,
        r#"{"Version":1,"ProtocolConfig":{GENESES},"Configuration":{"NetworkConfig":{"PeerSharing":false,"DiffusionMode":"InitiatorOnly"}}}"#,
        // An old flat file's string `Protocol`, which the node drops.
        r#"{"Version":1,"Protocol":"Cardano","ProtocolConfig":{GENESES},"Configuration":{"Network":{"PeerSharing":false,"DiffusionMode":"InitiatorOnly"}}}"#,
    ] {
        let (_dir, path) = file(&text.replace("GENESES", GENESES));
        let before = NodeConfig::load(&path).unwrap();
        for args in [
            ["set", "TargetNumberOfActivePeers", "31"],
            ["set", "CheckpointsFile", "x.json"],
        ] {
            let (ok, out) = run(&args, &path);
            assert!(ok, "{text}: {out}");
        }
        let after = NodeConfig::load(&path).unwrap_or_else(|e| panic!("{text}: {e:#}"));
        assert_eq!(after.target_number_of_active_peers, 31, "{text}");
        assert_eq!(after.checkpoints_file.as_deref(), Some("x.json"), "{text}");
        assert_eq!(after.peer_sharing, Some(false), "{text}");
        assert_eq!(after.diffusion_mode, before.diffusion_mode, "{text}");
        assert_eq!(after.byron_genesis_file.as_deref(), Some("b"), "{text}");
    }
}

#[test]
fn a_section_under_both_its_names_is_refused() {
    let old = r#""NetworkConfig":{"PeerSharing":false}"#;
    let new = r#""Network":{"DiffusionMode":"InitiatorOnly"}"#;
    for (beside, inside) in [
        (String::new(), format!("{old},{new}")),
        (format!("{old},"), new.to_string()),
        (format!("{new},"), old.to_string()),
        (format!("{old},{new},"), r#""MetricsPort":1"#.to_string()),
    ] {
        let text = format!(
            r#"{{"Version":2,{beside}"Configuration":{{"Protocol":{{{GENESES}}},{inside}}}}}"#
        );
        let (_dir, path) = file(&text);
        for args in [
            &["get", "PeerSharing"][..],
            &["set", "TargetNumberOfActivePeers", "31"],
            &["validate"],
        ] {
            let (ok, out) = run(args, &path);
            assert!(!ok, "{args:?} {text}: {out}");
            assert!(out.contains("'Network' is given twice"), "{out}");
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn set_removes_the_members_the_new_value_lacks() {
    let (_dir, path) = file(r#"{"TraceOptions": {"a": 1, "b": 2}, "l":[1,2]}"#);
    let (ok, out) = run(&["set", "TraceOptions", r#"{"a": 1}"#], &path);
    assert!(ok, "{out}");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        r#"{"TraceOptions": {"a": 1}, "l":[1,2]}"#
    );
}

#[test]
fn set_gives_a_null_the_type_of_the_schema() {
    let (_dir, path) = file(r#"{"MetricsPort": null, "PeerSharing": null, "Storage": null}"#);
    for args in [
        ["set", "MetricsPort", "5"],
        ["set", "PeerSharing", "true"],
        ["set", "Storage", r#"{"profile":"low-memory"}"#],
    ] {
        let (ok, out) = run(&args, &path);
        assert!(ok, "{out}");
    }
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        r#"{"MetricsPort": 5, "PeerSharing": true, "Storage": {"profile":"low-memory"}}"#
    );
}

#[test]
fn validate_refuses_what_the_node_refuses() {
    let protocol = format!(r#""Protocol":{{{GENESES}}}"#);
    let mut files = Vec::new();
    for version in ["0", "-1", "1.5"] {
        files.push(format!(
            r#"{{"Version":{version},"Configuration":{{{protocol}}}}}"#
        ));
    }
    for body in [
        // No geneses, or a hash missing.
        String::new(),
        protocol.replace(r#""ByronGenesisHash":"0","#, ""),
        format!(r#"{protocol},"Network":"Mainnet""#),
        format!(
            r#"{protocol},"Consensus":{{"ConsensusMode":"PraosMode","LowLevelGenesisOptions":{{}}}}"#
        ),
        protocol.replace(
            r#","DijkstraGenesisFile":"d","DijkstraGenesisHash":"0""#,
            "",
        ),
        format!(r#"{protocol},"Leios":{{"AnnouncementAgeLimits":{{"Send":2,"Receive":1}}}}"#),
        // Peer targets out of order, which the node refuses after reading.
        format!(
            r#"{protocol},"Network":{{"DeadlineTargetNumberOfActivePeers":9,"DeadlineTargetNumberOfEstablishedPeers":8}}"#
        ),
    ] {
        files.push(format!(r#"{{"Version":2,"Configuration":{{{body}}}}}"#));
    }
    // A flat file without geneses.
    files.push(r#"{"NetworkMagic":2}"#.to_string());
    for text in files {
        let (_dir, path) = file(&text);
        let node = NodeConfig::load(&path).and_then(|c| c.validate(path.parent().unwrap()));
        assert!(node.is_err(), "{text}");
        let (ok, out) = run(&["validate"], &path);
        assert!(!ok, "{text}: {out}");
        assert!(out.contains("dugite-node refuses the file"), "{out}");
        assert!(!out.contains("'Network': not read"), "{out}");
    }

    let (_dir, path) = file(&format!(
        r#"{{"Version":2.0,"Configuration":{{{protocol},"MetricsPort":null}}}}"#
    ));
    let (ok, out) = run(&["validate"], &path);
    assert!(ok, "{out}");
}

#[test]
fn validate_checks_the_genesis_files_that_are_there() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    fs::copy(shipped("preview/config.json"), &path).unwrap();
    let (ok, out) = run(&["validate"], &path);
    assert!(
        ok && out.contains("'byron-genesis.json' not found"),
        "{out}"
    );

    for era in ["byron", "shelley", "alonzo", "conway", "dijkstra"] {
        let name = format!("{era}-genesis.json");
        fs::copy(shipped(&format!("preview/{name}")), dir.path().join(name)).unwrap();
    }
    let (ok, out) = run(&["validate"], &path);
    assert!(ok && !out.contains("not found"), "{out}");

    fs::copy(
        shipped("mainnet/shelley-genesis.json"),
        dir.path().join("shelley-genesis.json"),
    )
    .unwrap();
    let (ok, out) = run(&["validate"], &path);
    assert!(
        !ok && out.contains("Shelley genesis hash mismatch"),
        "{out}"
    );
}

/// A producer's default for the known peers is 100, a relay's 150, and for the
/// root peers 100 and 60: 80 known is enough for a relay only.
#[test]
fn validate_warns_of_what_only_a_block_producer_refuses() {
    let (_dir, path) = file(&format!(
        r#"{{"Version":2,"Configuration":{{"Protocol":{{{GENESES}}}}}}}"#
    ));
    let warning = "refuses the file when it runs as a block producer";
    let (ok, out) = run(&["validate"], &path);
    assert!(ok && !out.contains(warning), "{out}");
    assert!(run(&["set", "TargetNumberOfKnownPeers", "80"], &path).0);
    let (ok, out) = run(&["validate"], &path);
    assert!(ok && out.contains(warning), "{out}");
}

/// cardano-node and dugite-node refuse these limits at startup, so `validate` fails on
/// them, with the node's own words and without a warning that says the same again.
#[test]
fn validate_refuses_the_limits_the_node_refuses() {
    let limits = |flat: bool, limits: &str| {
        let limits = format!(r#""AcceptedConnectionsLimit":{limits}"#);
        let (_dir, path) = file(&if flat {
            format!(r#"{{{GENESES},{limits}}}"#).replace(r#""0""#, &format!("\"{:064}\"", 0))
        } else {
            format!(
                r#"{{"Version":2,"Configuration":{{"Protocol":{{{GENESES}}},"Network":{{{limits}}}}}}}"#
            )
        });
        // What the node checks without its genesis files, which are not there: `validate`
        // makes the same two checks and only warns of the missing files.
        let node = NodeConfig::load(&path).and_then(|c| c.validate_values());
        let (ok, out) = run(&["validate"], &path);
        assert_eq!(
            ok,
            node.is_ok(),
            "validate and the node agree: the node: {node:?}\nvalidate: {out}"
        );
        (ok, out)
    };
    let refused = "dugite-node refuses the file";
    let warned = "cardano-node refuses a";
    let (ok, out) = limits(true, r#"{"hardLimit":600}"#);
    assert!(!ok && out.contains(refused), "{out}");
    assert!(out.contains("does not give softLimit, delay"), "{out}");
    assert!(!out.contains(warned), "said once: {out}");
    for (given, soft, hard) in [
        (r#"{"HardLimit":99}"#, 384, 99),
        (r#"{"SoftLimit":513}"#, 513, 512),
    ] {
        let (ok, out) = limits(false, given);
        assert!(!ok && out.contains(refused), "{out}");
        assert!(
            out.contains(&format!(
                "SoftLimit ({soft}) must be no greater than HardLimit ({hard})"
            )),
            "{out}"
        );
        assert!(!out.contains(warned), "said once: {out}");
    }
    // Equal is not above, and the flat reader does not compare them.
    let (ok, out) = limits(false, r#"{"HardLimit":384}"#);
    assert!(
        ok && !out.contains(refused) && !out.contains(warned),
        "{out}"
    );
    let (ok, out) = limits(true, r#"{"hardLimit":99,"softLimit":384,"delay":5}"#);
    assert!(
        ok && !out.contains(refused) && !out.contains(warned),
        "{out}"
    );
}

/// The Dijkstra genesis is one of the files the node needs.
#[test]
fn validate_names_a_dijkstra_genesis_that_is_not_there() {
    let flat = fs::read_to_string(shipped("mainnet/config-csj.json")).unwrap();
    let mut flat: serde_json::Value = serde_json::from_str(&flat).unwrap();
    for era in ["Byron", "Shelley", "Alonzo", "Conway", "Dijkstra"] {
        let key = format!("{era}GenesisFile");
        let genesis = shipped("mainnet").join(flat[&key].as_str().unwrap());
        flat[&key] = genesis.canonicalize().unwrap().to_str().unwrap().into();
    }
    let (_dir, path) = file(&flat.to_string());
    let (ok, out) = run(&["validate"], &path);
    assert!(ok && !out.contains("not found"), "{out}");

    flat["DijkstraGenesisFile"] = "absent.json".into();
    fs::write(&path, flat.to_string()).unwrap();
    let (_, out) = run(&["validate"], &path);
    assert!(out.contains("'absent.json' not found"), "{out}");
}

/// A file of an older format keeps its Dijkstra genesis under `Testing`, both keys of it:
/// the node drops what is there once `Protocol` states either.
#[test]
fn set_edits_a_dijkstra_genesis_where_an_older_format_has_it() {
    let geneses = GENESES.replace(
        r#","DijkstraGenesisFile":"d","DijkstraGenesisHash":"0""#,
        "",
    );
    for testing in [
        r#""DijkstraGenesisFile":"d","DijkstraGenesisHash":"0""#,
        r#""DijkstraGenesisHash":"0""#,
    ] {
        let (_dir, path) = file(&format!(
            r#"{{"Version":2,"Configuration":{{"Protocol":{{{geneses}}},"Testing":{{{testing}}}}}}}"#
        ));
        let (ok, out) = run(&["set", "DijkstraGenesisFile", "new.json"], &path);
        assert!(ok, "{testing}: {out}");
        let node = NodeConfig::load(&path).unwrap_or_else(|e| panic!("{testing}: {e:#}"));
        assert_eq!(node.dijkstra_genesis_file.as_deref(), Some("new.json"));
        assert_eq!(node.dijkstra_genesis_hash.as_deref(), Some("0"));
    }
}

#[test]
fn validate_accepts_what_init_writes() {
    for net in ["mainnet", "preview", "preprod"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let init = Command::new(env!("CARGO_BIN_EXE_dugite-config"))
            .args(["init", "--network", net, "--out"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(init.success());
        let (ok, out) = run(&["validate"], &path);
        assert!(ok, "{net}: {out}");
        assert!(!out.contains("HardForkAtEpoch"), "{net}: {out}");
        // The chain starts in the same era as with the configuration cardano-node ships.
        let ours = NodeConfig::load(&path).unwrap();
        let theirs = NodeConfig::load(&shipped(&format!("{net}/config.json"))).unwrap();
        assert_eq!(
            ours.hard_fork_triggers(),
            theirs.hard_fork_triggers(),
            "{net}"
        );
        assert_eq!(
            ours.hard_fork_triggers().is_empty(),
            net != "preview",
            "{net}"
        );
        let (ok, out) = run(&["validate"], &shipped(&format!("{net}/config.json")));
        assert!(ok && !out.contains("HardForkAtEpoch"), "{net}: {out}");
    }
}

#[cfg(unix)]
#[test]
fn a_save_through_a_link_changes_the_file_it_names() {
    let (dir, link) = (tempfile::tempdir().unwrap(), "link.json");
    let real = dir.path().join("etc/real.json");
    fs::create_dir(dir.path().join("etc")).unwrap();
    fs::write(&real, r#"{"MetricsPort": 1}"#).unwrap();
    let link = dir.path().join(link);
    std::os::unix::fs::symlink("etc/real.json", &link).unwrap();
    let (ok, out) = run(&["set", "MetricsPort", "2"], &link);
    assert!(ok, "{out}");
    assert_eq!(fs::read_to_string(&real).unwrap(), r#"{"MetricsPort": 2}"#);
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("etc/real.json"),
        "the link is still a link"
    );
}

/// The one part of ownership a test without root can see: the group.
#[cfg(unix)]
#[test]
fn a_save_keeps_the_group_of_the_file() {
    use std::os::unix::fs::{chown, MetadataExt};
    let (_dir, path) = file(r#"{"MetricsPort": 1}"#);
    let default = fs::metadata(&path).unwrap().gid();
    let groups = Command::new("id").arg("-G").output().unwrap().stdout;
    let groups = String::from_utf8(groups).unwrap();
    let other = groups
        .split_whitespace()
        .map(|g| g.parse::<u32>().unwrap())
        .find(|g| *g != default && chown(&path, None, Some(*g)).is_ok());
    let Some(other) = other else {
        eprintln!("skipped: this user is in one group only");
        return;
    };
    let (ok, out) = run(&["set", "MetricsPort", "2"], &path);
    assert!(ok, "{out}");
    assert_eq!(fs::metadata(&path).unwrap().gid(), other);
}
