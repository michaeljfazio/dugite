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

use dugite_node::config::NodeConfig;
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

/// `helm template t charts/dugite-node` with `sets`, as `Ok(stdout)` or `Err(stderr)`.
/// `None` when the opt-out is set.
fn helm(network: &str, sets: &[&str], show_only: Option<&str>) -> Option<Result<String, String>> {
    if skip_helm_tests(
        std::env::var_os("CI").is_some(),
        std::env::var_os("DUGITE_SKIP_HELM_TESTS").is_some(),
    )
    .unwrap_or_else(|e| panic!("{e}"))
    {
        eprintln!("SKIPPED, nothing was checked: DUGITE_SKIP_HELM_TESTS is set");
        return None;
    }
    let mut cmd = Command::new("helm");
    cmd.arg("template")
        .arg("t")
        .arg(repo().join("charts/dugite-node"))
        .args(["--set", &format!("network.name={network}")]);
    if let Some(t) = show_only {
        cmd.args(["--show-only", t]);
    }
    for s in sets {
        // `--set` has no form for an empty list.
        let flag = if s.ends_with("=[]") {
            "--set-json"
        } else {
            "--set"
        };
        cmd.args([flag, s]);
    }
    let out = cmd.output().unwrap_or_else(|e| {
        panic!("cannot run `helm` ({e}); install it or set DUGITE_SKIP_HELM_TESTS=1")
    });
    Some(if out.status.success() {
        Ok(String::from_utf8(out.stdout).unwrap())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    })
}

/// The block scalar after `  <key>: |` in a ConfigMap render, indented four spaces, parsed.
fn data_block(text: &str, key: &str) -> Value {
    let header = format!("  {key}: |");
    let body: Vec<&str> = text
        .lines()
        .skip_while(|l| l.trim_end() != header)
        .skip(1)
        .take_while(|l| l.starts_with("    ") || l.is_empty())
        .map(|l| l.get(4..).unwrap_or(""))
        .collect();
    assert!(!body.is_empty(), "no {key} in the render:\n{text}");
    serde_json::from_str(&body.join("\n")).unwrap_or_else(|e| panic!("{key} is not JSON: {e}"))
}

/// `helm template` of the network ConfigMap with `sets`, its `config.json` parsed, and
/// checked to be a configuration dugite's own reader accepts.
/// `None` when the opt-out is set.
fn render(network: &str, sets: &[&str]) -> Option<Value> {
    let text = helm(network, sets, Some("templates/configmap-network.yaml"))?
        .unwrap_or_else(|e| panic!("helm template failed: {e}"));
    let config = data_block(&text, "config.json");
    NodeConfig::from_document(config.clone())
        .unwrap_or_else(|e| panic!("dugite refuses the rendered {network} config {sets:?}: {e:#}"));
    Some(config)
}

/// The topology ConfigMap's two files, parsed.
fn render_topology(network: &str, sets: &[&str]) -> Option<(Value, Value)> {
    let text = helm(network, sets, Some("templates/configmap.yaml"))?
        .unwrap_or_else(|e| panic!("helm template failed: {e}"));
    Some((
        data_block(&text, "topology.json"),
        data_block(&text, "peer-snapshot.json"),
    ))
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

/// 11.2.4 does not enable experimental hard forks on any network, and the chart renders
/// that. `true` is refused at render time: cardano-node (`cardano-config` `Testing.hs`
/// `finalizeTesting`) and dugite (`read_testing`) both refuse the flag without a Dijkstra
/// genesis, which the image does not ship, so rendering it would be a config the node cannot
/// start on.
#[test]
fn experimental_hard_forks_are_off_and_the_chart_value_cannot_turn_them_on() {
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
    let on = helm("preview", &["experimentalHardForksEnabled=true"], None).unwrap();
    let err = on.expect_err("the chart renders a config the node refuses");
    assert!(
        err.contains("experimentalHardForksEnabled") && err.contains("Dijkstra"),
        "{err}"
    );
}

/// Default topology: the release's, `peerSnapshotFile` included, with the release's snapshot
/// beside it; the Genesis-mode chart has the big ledger peers it needs. Set values replace
/// only their own key.
#[test]
fn the_default_topology_is_the_shipped_one_with_its_peer_snapshot() {
    for net in NETWORKS {
        let Some((topology, snapshot)) = render_topology(net, &[]) else {
            return;
        };
        let dir = repo().join("config").join(net);
        let file = |f: &str| -> Value {
            serde_json::from_slice(&std::fs::read(dir.join(f)).unwrap()).unwrap()
        };
        assert_eq!(topology, file("topology.json"), "{net} topology");
        assert_eq!(snapshot, file("peer-snapshot.json"), "{net} peer snapshot");
        // The topology names the snapshot relative to itself, so the snapshot is mounted
        // beside it.
        assert_eq!(topology["peerSnapshotFile"], json!("peer-snapshot.json"));
    }
    let (set, _) = render_topology(
        "mainnet",
        &[
            "topology.useLedgerAfterSlot=5",
            "topology.bootstrapPeers[0].address=x.example",
        ],
    )
    .unwrap();
    assert_eq!(set["useLedgerAfterSlot"], json!(5));
    assert_eq!(set["bootstrapPeers"][0]["address"], json!("x.example"));
    assert_eq!(set["peerSnapshotFile"], json!("peer-snapshot.json"));
    assert_eq!(
        set["publicRoots"],
        shipped_topology("mainnet")["publicRoots"]
    );
}

/// A producer behind its relays has no bootstrap peers, which `false` says (null is the
/// release's list), and its relays are trustable as the values say.
#[test]
fn a_producer_can_have_its_relays_only() {
    let relay = [
        "role=producer",
        "consensusMode=praos",
        "topology.localRoots[0].accessPoints[0].address=relay.example",
        "topology.localRoots[0].accessPoints[0].port=3001",
        "topology.localRoots[0].advertise=false",
        "topology.localRoots[0].valency=1",
        "topology.useLedgerAfterSlot=-1",
    ];
    let with = |more: &[&'static str]| [&relay[..], more].concat();
    let relays_only = with(&[
        "topology.bootstrapPeers=false",
        "topology.localRoots[0].trustable=true",
    ]);
    let Some((topology, _)) = render_topology("mainnet", &relays_only) else {
        return;
    };
    assert_eq!(topology.get("bootstrapPeers"), None, "{topology}");
    assert_eq!(topology["useLedgerAfterSlot"], json!(-1));
    let group = &topology["localRoots"][0];
    assert_eq!(group["trustable"], json!(true));
    assert_eq!(group["accessPoints"][0]["address"], json!("relay.example"));

    // Unset is still the release's list.
    let (unset, _) = render_topology("mainnet", &with(&[])).unwrap();
    assert_eq!(
        unset["bootstrapPeers"],
        shipped_topology("mainnet")["bootstrapPeers"]
    );
    let refused = helm("mainnet", &["topology.bootstrapPeers=true"], None).unwrap();
    let err = refused.expect_err("true is no list");
    assert!(err.contains("topology.bootstrapPeers is a list"), "{err}");
}

fn shipped_topology(network: &str) -> Value {
    serde_json::from_slice(
        &std::fs::read(repo().join("config").join(network).join("topology.json")).unwrap(),
    )
    .unwrap()
}

/// The deployment mounts the snapshot where the topology's relative `peerSnapshotFile` finds it.
#[test]
fn the_deployment_mounts_the_snapshot_beside_the_topology() {
    let Some(text) = helm("mainnet", &[], Some("templates/deployment.yaml")) else {
        return;
    };
    let text = text.unwrap();
    assert!(
        text.contains("mountPath: /etc/dugite/topology.json"),
        "{text}"
    );
    assert!(
        text.contains("mountPath: /etc/dugite/peer-snapshot.json"),
        "{text}"
    );
    assert!(text.contains("subPath: peer-snapshot.json"), "{text}");
    // Both ConfigMap files are mounted read-only.
    for sub in ["subPath: topology.json", "subPath: peer-snapshot.json"] {
        let at = text.find(sub).unwrap_or_else(|| panic!("no {sub}: {text}"));
        let next = text[at + sub.len()..].lines().nth(1).unwrap_or("").trim();
        assert_eq!(
            next, "readOnly: true",
            "{sub} is not mounted read-only: {text}"
        );
    }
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

/// Behind a Service that hides the peers' addresses, a limit per address would hold for all
/// peers together.
#[test]
fn a_service_that_hides_the_peers_addresses_has_no_limits_per_address() {
    let limits = |sets: &[&str]| {
        let config = render("preview", sets)?;
        let get = |key: &str| config["Configuration"].get(key).cloned();
        Some([get("MaxInboundPerIp"), get("PerIpRateLimitN2n")])
    };
    let Some(default) = limits(&[]) else {
        return;
    };
    assert_eq!(default, [None, None], "ClusterIP: the node's defaults");
    let none = [Some(json!(0)), Some(json!(0))];
    let policy = |sets: &[&str]| {
        let text = helm("preview", sets, Some("templates/service.yaml")).unwrap();
        text.unwrap().contains("externalTrafficPolicy: Local")
    };
    for kind in ["LoadBalancer", "NodePort"] {
        let kind = format!("service.type={kind}");
        assert_eq!(limits(&[&kind]).unwrap(), none, "{kind}");
        assert!(!policy(&[&kind]));
        let local = [kind.as_str(), "service.externalTrafficPolicy=Local"];
        assert_eq!(limits(&local).unwrap(), [None, None], "{kind}, Local");
        assert!(policy(&local));
        let set = [kind.as_str(), "network.maxInboundPerIp=64"];
        assert_eq!(limits(&set).unwrap(), [Some(json!(64)), Some(json!(0))]);
    }
    // Kubernetes refuses the policy on a ClusterIP Service.
    assert!(!policy(&["service.externalTrafficPolicy=Local"]));
    let zero = ["network.maxInboundPerIp=0", "network.perIpRateLimitN2n=0"];
    assert_eq!(limits(&zero).unwrap(), none);
}

/// The name, type and port names of every Service in the render.
fn services(sets: &[&str]) -> Option<Vec<(String, String, Vec<String>)>> {
    let text = helm("preview", sets, Some("templates/service.yaml"))?.unwrap();
    let value = |document: &str, key: &str| -> Vec<String> {
        let lines = document.lines().map(str::trim);
        lines
            .filter_map(|l| l.trim_start_matches("- ").strip_prefix(key))
            .map(|v| v.trim().to_string())
            .collect()
    };
    let documents = text.split("\n---").filter(|d| d.contains("kind: Service"));
    Some(
        documents
            .map(|d| {
                let mut names = value(d, "name:");
                (names.remove(0), value(d, "type:").remove(0), names)
            })
            .collect(),
    )
}

/// A Service that is reachable from outside carries the metrics port only when asked to.
/// One Service in the cluster always has it, for Prometheus.
#[test]
fn a_public_service_does_not_publish_the_metrics_port_unless_asked() {
    let service = |name: &str, kind: &str, ports: &[&str]| {
        let ports = ports.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        (name.to_string(), kind.to_string(), ports)
    };
    let main = "t-dugite-node";
    let both = ["n2n", "metrics"];
    let Some(default) = services(&[]) else {
        return;
    };
    assert_eq!(default, [service(main, "ClusterIP", &both)]);
    for kind in ["LoadBalancer", "NodePort"] {
        let set = format!("service.type={kind}");
        assert_eq!(
            services(&[&set]).unwrap(),
            [
                service(main, kind, &["n2n"]),
                service("t-dugite-node-metrics", "ClusterIP", &["metrics"])
            ]
        );
        assert_eq!(
            services(&[&set, "metrics.public=true"]).unwrap(),
            [service(main, kind, &both)]
        );
        assert_eq!(
            services(&[&set, "metrics.enabled=false"]).unwrap(),
            [service(main, kind, &["n2n"])]
        );
    }
}

/// The producer's NetworkPolicy names who may connect to the metrics port.
#[test]
fn the_producers_metrics_port_is_open_to_a_configurable_source() {
    let policy = |sets: &[&str]| {
        let sets = [&["role=producer"], sets].concat();
        let text = helm("preview", &sets, Some("templates/networkpolicy.yaml"))?.unwrap();
        // The rule with the metrics port, without white space.
        let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let rules = compact.split("- from:").map(|r| r.trim().to_string());
        Some(rules.filter(|r| r.contains("12796")).collect::<Vec<_>>())
    };
    let ports = "ports: - port: 12796 protocol: TCP";
    let Some(default) = policy(&[]) else {
        return;
    };
    assert_eq!(default.len(), 1);
    let expected = format!("- namespaceSelector: {{}} {ports}");
    assert!(default[0].starts_with(&expected), "{default:?}");
    let set = policy(&["networkPolicy.metricsFrom[0].ipBlock.cidr=10.1.0.0/16"]).unwrap();
    let expected = format!("- ipBlock: cidr: 10.1.0.0/16 {ports}");
    assert!(set.len() == 1 && set[0].starts_with(&expected), "{set:?}");
    // Not a rule without a source, which would admit everyone.
    let none = policy(&["networkPolicy.metricsFrom=[]"]).unwrap();
    assert!(none.is_empty(), "{none:?}");
    // As after `helm upgrade --reuse-values` from a chart that did not have the value.
    assert_eq!(
        policy(&["networkPolicy.metricsFrom=null"]).unwrap(),
        default
    );
}

/// The kubelet connects to the pod's address, so the node must not listen on loopback,
/// its own default and the address in the release's config.
#[test]
fn the_metrics_server_listens_where_the_probes_reach_it() {
    let deployment = |sets: &[&str]| {
        let text = helm("preview", sets, Some("templates/deployment.yaml"))?;
        Some(text.map(|t| t.split_whitespace().collect::<Vec<_>>().join(" ")))
    };
    let Some(default) = deployment(&[]) else {
        return;
    };
    let default = default.unwrap();
    let host = "- name: DUGITE_METRICS_HOST value:";
    assert!(
        default.contains(&format!("{host} \"0.0.0.0\"")),
        "{default}"
    );
    assert!(default.contains("livenessProbe: "), "{default}");
    // As after `helm upgrade --reuse-values` from a chart that did not have the value.
    let unset = deployment(&["metrics.host=null"]).unwrap();
    assert_eq!(unset.unwrap(), default);

    for loopback in ["127.0.0.1", "localhost", "::1"] {
        let set = format!("metrics.host={loopback}");
        let refused = deployment(&[&set]).unwrap().unwrap_err();
        assert!(refused.contains("probes cannot reach"), "{refused}");
        let no_probes = [&set, "livenessProbe=null", "readinessProbe=null"];
        let text = deployment(&no_probes).unwrap().unwrap();
        assert!(text.contains(&format!("{host} \"{loopback}\"")), "{text}");
    }
}

/// The init container runs at every start of the pod. It must not import over a database that is
/// there, and its download belongs on the volume of the database.
#[test]
fn the_import_skips_a_database_with_blocks_and_downloads_to_its_volume() {
    let deployment = |network: &str, sets: &[&str]| {
        let text = helm(network, sets, Some("templates/deployment.yaml"))?.unwrap();
        // Without the comments.
        let lines = text.lines().filter(|l| !l.trim_start().starts_with('#'));
        let words = lines.flat_map(str::split_whitespace);
        Some(words.collect::<Vec<_>>().join(" "))
    };
    let Some(default) = deployment("preview", &[]) else {
        return;
    };
    let import = "args: - mithril-import - --network-magic - \"2\" - --database-path - /data/db \
                  - --temp-dir - /data/db/mithril-tmp - --skip-if-present - --include-ancillary \
                  volumeMounts: - name: data mountPath: /data/db ";
    assert!(default.contains(import), "{default}");
    let off = deployment("preview", &["mithril.enabled=false"]).unwrap();
    assert!(!off.contains("mithril"), "{off}");
    // Another network, without the ledger state.
    let mainnet = deployment("mainnet", &["mithril.includeAncillary=false"]).unwrap();
    let import = import
        .replace("\"2\"", "\"764824073\"")
        .replace("--include-ancillary", "--no-include-ancillary");
    assert!(mainnet.contains(&import), "{mainnet}");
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
