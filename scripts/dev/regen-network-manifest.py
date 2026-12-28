#!/usr/bin/env python3
"""Regenerate config/cardano-node-release.manifest for a cardano-node release.

dugite ships the network files of a pinned cardano-node release under
config/<network>/. This script records, for each shipped file, its sha256 and
the sha256 of the release file it comes from, so that the test
`crates/dugite-node/tests/shipped_network_files.rs` can fail when a shipped file
drifts from the release without needing the release on disk.

Usage, when a new cardano-node release ships:

  1. Unpack the release bundle (its `share/{mainnet,preview,preprod}/` holds the
     network files) and verify it against the release's own SHA256 list.
  2. Copy the release's topology.json, peer-snapshot.json and config.json (and
     the genesis files, if they changed) over config/<network>/. A difference
     dugite genuinely needs goes in DELTAS below with its reason; there is none
     otherwise.
  3. Run, from the repo root:

       python3 -I scripts/dev/regen-network-manifest.py \\
           <bundle-dir>/share <cardano-node-version> <cardano-node-git-rev>

     It refuses a shipped file that differs from the release and has no DELTAS
     entry, so a hand edit cannot slip into the manifest.
  4. Review `git diff config/cardano-node-release.manifest`, run
     `cargo nextest run -p dugite-node --test shipped_network_files`, and update
     the version named in config/README.md.

The manifest is the pin: the test reads only it and the files under config/.
"""
import hashlib
import os
import sys

NETWORKS = ("mainnet", "preview", "preprod")

# Files shipped under config/<network>/, and the release file each comes from
# (relative to <bundle>/<network>/).
FILES = [
    ("topology.json", "topology.json"),
    ("peer-snapshot.json", "peer-snapshot.json"),
    ("config.json", "config.json"),
    ("byron-genesis.json", "byron-genesis.json"),
    ("shelley-genesis.json", "shelley-genesis.json"),
    ("alonzo-genesis.json", "alonzo-genesis.json"),
    ("conway-genesis.json", "conway-genesis.json"),
    ("dijkstra-genesis.json", "dijkstra-genesis.json"),
]
# Shipped when the release has one (mainnet and preview).
OPTIONAL_FILES = [("checkpoints.json", "checkpoints.json")]
# Side configs for running cardano-node itself (cross-validation). They are the
# release's own files, one network at a time.
CN_FILES = {
    "preview": [("cn-topology.json", "topology.json"), ("cn-config.json", "config.json")],
    "preprod": [
        ("cn-topology.json", "topology.json"),
        ("cn-config.json", "config.json"),
        ("cn-preprod-oracle-config.json", "config.json"),
    ],
}

# The topology and its peer snapshot belong together and do not depend on the format of
# the configuration.
KEPT_11_2_4 = "cardano-node 11.2.4's file, unedited"

# Shipped files that differ from the release, with the reason. Keyed by
# (network, shipped file name).
DELTAS = {
    ("mainnet", "config.json"): (
        "Configuration.MetricsPort 12800 added (dugite reads it, cardano-node ignores it: a port "
        "per network so nodes on two networks do not collide)"
    ),
    ("preprod", "config.json"): (
        "Configuration.MetricsPort 12799 added (dugite reads it, cardano-node ignores it: a port "
        "per network so nodes on two networks do not collide)"
    ),
    ("preprod", "cn-preprod-oracle-config.json"): (
        "PrometheusSimple port 12798 -> 12799 so the oracle runs beside another cardano-node"
    ),
    **{
        (net, name): KEPT_11_2_4
        for net, names in {
            "mainnet": ["topology.json", "peer-snapshot.json"],
            "preview": ["topology.json", "peer-snapshot.json", "cn-topology.json"],
            "preprod": ["topology.json", "peer-snapshot.json", "cn-topology.json"],
        }.items()
        for name in names
    },
}


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    bundle, version, rev = sys.argv[1:]
    root = os.getcwd()
    cfg = os.path.join(root, "config")
    if not os.path.isdir(cfg):
        sys.exit("run from the repo root (no config/ here)")
    rows = []
    for net in NETWORKS:
        entries = list(FILES) + CN_FILES.get(net, [])
        entries += [e for e in OPTIONAL_FILES if os.path.exists(os.path.join(bundle, net, e[1]))]
        for shipped, upstream in entries:
            sp = os.path.join(cfg, net, shipped)
            up = os.path.join(bundle, net, upstream)
            if not os.path.exists(up):
                sys.exit(f"release has no {up}")
            if not os.path.exists(sp):
                sys.exit(f"missing shipped file {sp}")
            s, u = sha256(sp), sha256(up)
            delta = DELTAS.get((net, shipped), "")
            if s != u and not delta:
                sys.exit(
                    f"config/{net}/{shipped} differs from the release's {upstream} and has "
                    "no DELTAS entry: copy the release file, or record why it differs"
                )
            if s == u and delta:
                sys.exit(f"config/{net}/{shipped} equals the release file; drop its DELTAS entry")
            rows.append((s, f"{net}/{shipped}", f"{net}/{upstream}", u, delta))
    out = os.path.join(cfg, "cardano-node-release.manifest")
    with open(out, "w") as f:
        f.write(f"# source: cardano-node {version} release, git rev {rev}\n")
        f.write("# Pins the network files under config/ to that release by sha256.\n")
        f.write("# Checked by crates/dugite-node/tests/shipped_network_files.rs.\n")
        f.write("# Regenerate with scripts/dev/regen-network-manifest.py (see its header).\n")
        f.write("# columns (tab separated): shipped sha256, shipped path (under config/),\n")
        f.write("#   release path (under share/), release sha256, difference from the release\n")
        f.write("#   (empty: the shipped file is the release file byte for byte)\n")
        for r in rows:
            f.write("\t".join(r) + "\n")
    print(f"wrote {out}: {len(rows)} files")


if __name__ == "__main__":
    main()
