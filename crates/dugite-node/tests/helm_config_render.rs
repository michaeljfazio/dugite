//! The Helm chart's generated node configuration is cardano-node 11.2.4's, plus only what a
//! chart value asks for.
//!
//! The chart renders `config.json` from `charts/dugite-node/files/<network>-config.json`
//! (pinned to the release by `shipped_network_files`). With default values the render must
//! equal the shipped config, apart from the genesis and checkpoints paths (absolute in the
//! image) and `MetricsPort` (the chart's own port). Before this the chart wrote a flat config
//! of its own: `ExperimentalHardForksEnabled: true` was one value away, and its peer targets
//! were values nobody had checked against the release.
//!
//! Needs the `helm` binary. A machine without one must say so with `DUGITE_SKIP_HELM_TESTS=1`;
//! a missing binary is never a silent pass.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

const NETWORKS: [&str; 3] = ["mainnet", "preview", "preprod"];

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Whether the tests are skipped: only on a machine that says so, never under CI, where a
/// skipped test is a test that silently stopped guarding the chart.
fn skip_helm_tests(ci: bool, skip: bool) -> Result<bool, String> {
    if ci && skip {
        return Err(
            "DUGITE_SKIP_HELM_TESTS is set while CI is set: the Helm render tests \
                    cannot be skipped in CI. Unset it and install helm."
                .to_string(),
        );
    }
    Ok(skip)
}

/// `helm template` of the network ConfigMap with `sets`, its `config.json` parsed.
/// `None` when the opt-out is set.
fn render(network: &str, sets: &[&str]) -> Option<Value> {
    if skip_helm_tests(
        std::env::var_os("CI").is_some(),
        std::env::var_os("DUGITE_SKIP_HELM_TESTS").is_some(),
    )
    .unwrap_or_else(|e| panic!("{e}"))
    {
        return None;
    }
    let mut cmd = Command::new("helm");
    cmd.arg("template")
        .arg("t")
        .arg(repo().join("charts/dugite-node"))
        .args(["--set", &format!("network.name={network}")])
        .args(["--show-only", "templates/configmap-network.yaml"]);
    for s in sets {
        cmd.args(["--set", s]);
    }
    let out = cmd.output().unwrap_or_else(|e| {
        panic!("cannot run `helm` ({e}); install it or set DUGITE_SKIP_HELM_TESTS=1")
    });
    assert!(
        out.status.success(),
        "helm template failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    // The block scalar after `config.json: |`, indented four spaces.
    let body: Vec<&str> = text
        .lines()
        .skip_while(|l| l.trim_end() != "  config.json: |")
        .skip(1)
        .take_while(|l| l.starts_with("    "))
        .map(|l| &l[4..])
        .collect();
    assert!(!body.is_empty(), "no config.json in the render:\n{text}");
    Some(serde_json::from_str(&body.join("\n")).expect("the rendered config.json is JSON"))
}

fn shipped(network: &str) -> Value {
    let p = repo().join("config").join(network).join("config.json");
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

/// The rendered config with the image paths made relative and `MetricsPort` removed.
fn normalised(mut v: Value, network: &str) -> Value {
    let prefix = format!("/opt/dugite/config/{network}/");
    let protocol = v["Configuration"]["Protocol"].as_object_mut().unwrap();
    for key in [
        "ByronGenesisFile",
        "ShelleyGenesisFile",
        "AlonzoGenesisFile",
        "ConwayGenesisFile",
        "CheckpointsFile",
    ] {
        if let Some(Value::String(path)) = protocol.get_mut(key) {
            if let Some(rel) = path.strip_prefix(&prefix) {
                *path = rel.to_string();
            }
        }
    }
    v["Configuration"]
        .as_object_mut()
        .unwrap()
        .remove("MetricsPort");
    integral_floats_as_integers(&mut v);
    v
}

/// Helm's JSON round trip writes the release's `2.0` as `2`; the two are the same number
/// (a tracing frequency dugite does not read), so compare them as one.
fn integral_floats_as_integers(v: &mut Value) {
    match v {
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if n.is_f64() && f.fract() == 0.0 && f.abs() < 9.0e15 {
                    *v = json!(f as i64);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(integral_floats_as_integers),
        Value::Object(o) => o.values_mut().for_each(integral_floats_as_integers),
        _ => {}
    }
}

/// With default values the chart's config is cardano-node 11.2.4's: every key and value, the
/// tracing, storage, `Consensus` (GenesisMode) and `Testing` sections included.
#[test]
fn the_default_render_is_the_shipped_release_config() {
    let mut checked = 0;
    for net in NETWORKS {
        let Some(rendered) = render(net, &[]) else {
            return;
        };
        assert_eq!(
            rendered["Configuration"]["MetricsPort"],
            json!(12796),
            "{net}: the chart's own metrics port"
        );
        // Every path is absolute in the image: the render must say so, so a relative path
        // (which would resolve beside the mounted config, where no genesis is) cannot pass.
        for key in [
            "ByronGenesisFile",
            "ShelleyGenesisFile",
            "AlonzoGenesisFile",
            "ConwayGenesisFile",
        ] {
            let p = rendered["Configuration"]["Protocol"][key].as_str().unwrap();
            assert!(
                p.starts_with(&format!("/opt/dugite/config/{net}/")),
                "{net} {key}: {p}"
            );
        }
        assert_eq!(
            normalised(rendered, net),
            normalised(shipped(net), net),
            "{net}: the rendered config differs from the shipped one"
        );
        checked += 1;
    }
    assert_eq!(checked, NETWORKS.len());
}

/// 11.2.4 does not enable experimental hard forks on any network; the chart renders that, and
/// only the chart value turns it on.
#[test]
fn experimental_hard_forks_are_off_unless_the_chart_value_turns_them_on() {
    let Some(off) = render("preview", &[]) else {
        return;
    };
    assert_eq!(
        off["Configuration"]["Testing"]["ExperimentalHardForksEnabled"],
        json!(false)
    );
    for net in ["mainnet", "preprod"] {
        let r = render(net, &[]).unwrap();
        assert_ne!(
            r["Configuration"]["Testing"]["ExperimentalHardForksEnabled"],
            json!(true),
            "{net}"
        );
    }
    let on = render("preview", &["experimentalHardForksEnabled=true"]).unwrap();
    assert_eq!(
        on["Configuration"]["Testing"]["ExperimentalHardForksEnabled"],
        json!(true)
    );
}

/// A chart value reaches the config under the key the node reads; unset values write nothing
/// (so the node's own role-dependent defaults apply).
#[test]
fn chart_values_are_written_only_when_set() {
    let Some(default) = render("preview", &[]) else {
        return;
    };
    let net = &default["Configuration"]["Network"];
    for key in [
        "DeadlineTargetNumberOfRootPeers",
        "DeadlineTargetNumberOfKnownPeers",
        "PeerSharing",
        "DiffusionMode",
    ] {
        assert!(net.get(key).is_none(), "{key} is written by default: {net}");
    }
    assert!(default["Configuration"].get("MinSeverity").is_none());

    let set = render(
        "preview",
        &[
            "network.targetRootPeers=7",
            "network.peerSharing=false",
            "network.diffusionMode=InitiatorOnly",
            "logging.minSeverity=Debug",
        ],
    )
    .unwrap();
    let c = &set["Configuration"];
    assert_eq!(c["Network"]["DeadlineTargetNumberOfRootPeers"], json!(7));
    assert_eq!(c["Network"]["PeerSharing"], json!(false));
    assert_eq!(c["Network"]["DiffusionMode"], json!("InitiatorOnly"));
    assert_eq!(c["MinSeverity"], json!("Debug"));
    // The rest of the release's Network section is still there.
    assert_eq!(c["Network"]["ExperimentalProtocolsEnabled"], json!(false));
}

/// The opt-out works on a developer machine and is refused under CI.
#[test]
fn the_skip_opt_out_is_refused_under_ci() {
    assert_eq!(skip_helm_tests(false, true), Ok(true));
    assert_eq!(skip_helm_tests(false, false), Ok(false));
    assert_eq!(skip_helm_tests(true, false), Ok(false));
    let err = skip_helm_tests(true, true).unwrap_err();
    assert!(
        err.contains("DUGITE_SKIP_HELM_TESTS") && err.contains("CI"),
        "{err}"
    );
}
