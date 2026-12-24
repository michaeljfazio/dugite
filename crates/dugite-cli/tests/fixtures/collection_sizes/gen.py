"""Records what cardano-cli writes for collections of 23 entries and more.

    python3 gen.py <cardano-cli 11.7.0.0> <new work folder> > cardano-cli-11.7.json

No node is needed. The keys are hashes of numbers. `args` are dugite-cli's, which has
other names than cardano-cli for some options.
"""

import hashlib
import json
import os
import subprocess
import sys

CLI, WORK = sys.argv[1:3]
os.makedirs(WORK)
os.chdir(WORK)
NET = ["--testnet-magic", "42"]
ANCHOR = "00" * 31 + "01"
MOST = 30
FILES, CASES = {}, []


def run(args):
    done = subprocess.run([CLI, *args], capture_output=True, text=True)
    if done.returncode:
        raise SystemExit(f"{args}\n{done.stderr}")
    return done.stdout.strip()


def raw(kind, i):
    return hashlib.blake2b(b"%d-%d" % (kind, i), digest_size=32).digest()


def store(name, content):
    FILES[name] = content
    with open(name, "w") as file:
        json.dump(content, file)
    return name


def key(name, kind, bits):
    return store(name, {"type": kind, "description": "", "cborHex": "5820" + bits.hex()})


def times(option, values):
    return [x for value in values for x in (option, value)]


def case(name, n, theirs, ours=None):
    """Both write `out`; the file of cardano-cli is what the other has to write."""
    run([*theirs, "--out-file", "out"])
    with open("out") as file:
        cbor = json.load(file)["cborHex"]
    CASES.append({"name": f"{name} {n}", "args": ours or theirs, "cborHex": cbor})
    return cbor


def made(name, args):
    """A file that cardano-cli writes and both read."""
    if name not in FILES:
        run([*args, "--out-file", name])
        with open(name) as file:
            store(name, json.load(file))
    return name


def txid(i):
    return raw(5, i).hex() + "#1"


owners = [key(f"s{i}.vkey", "StakeVerificationKeyShelley_ed25519", raw(1, i)) for i in range(MOST)]
signers = [key(f"p{i}.skey", "PaymentSigningKeyShelley_ed25519", raw(2, i)) for i in range(24)]
key("cold.vkey", "StakePoolVerificationKey_ed25519", raw(3, 0))
key("vrf.vkey", "VrfVerificationKey_PraosVRF", raw(4, 0))
hashes = [hashlib.blake2b(raw(1, i), digest_size=28).hexdigest() for i in range(MOST)]
accounts = [
    run(["conway", "stake-address", "build", "--stake-verification-key-file", owner, *NET])
    for owner in owners[:24]
]
scripts = [store(f"n{i}.json", {"type": "sig", "keyHash": hashes[i]}) for i in range(24)]
policies = [run(["hash", "script", "--script-file", script]) for script in scripts]
address = run(["conway", "address", "build", "--payment-script-file", scripts[0], *NET])


def pool(name, n, owners, relays):
    keys = ["--cold-verification-key-file", "cold.vkey", "--vrf-verification-key-file", "vrf.vkey"]
    return case(
        name,
        n,
        ["conway", "stake-pool", "registration-certificate", *keys, "--pool-pledge", "1", "--pool-cost", "2", "--pool-margin", "1/2"]
        + ["--pool-reward-account-verification-key-file", "s0.vkey"]
        + times("--pool-owner-stake-verification-key-file", owners) + relays + NET,
        ["stake-pool", "registration-certificate", *keys, "--pledge", "1", "--cost", "2", "--margin", "1/2"]
        + ["--reward-account-verification-key-file", "s0.vkey"]
        + times("--pool-owner-verification-key-file", owners) + relays + NET,
    )


for n in (23, 24, 30):
    pool("pool owners", n, owners[:n], [])
    relays = times("--multi-host-pool-relay", [f"r{i:02}.example" for i in range(n)])
    pool("pool relays", n, owners[:1], relays)
    # An owner given twice is in the set once.
    pool("pool owners, two of them twice", n, owners[:n] + owners[:2], [])

for n in (23, 24):
    theirs = ["conway", "governance", "action", "update-committee", "--testnet", "--governance-action-deposit", "1"]
    theirs += ["--deposit-return-stake-verification-key-file", "s0.vkey"]
    ours = ["governance", "action", "update-committee", "--deposit", "1", "--return-addr", accounts[0]]
    common = ["--anchor-url", "a", "--anchor-data-hash", ANCHOR, "--threshold", "1/2"]
    members = times("--remove-cc-cold-verification-key-hash", hashes[:n])
    case("committee members removed", n, theirs + common + members, ours + common + members)
    option = "--add-cc-cold-verification-key-hash"
    case(
        "committee members added",
        n,
        theirs + common + [x for h in hashes[:n] for x in (option, h, "--epoch", "9")],
        ours + common + times(option, [h + ",9" for h in hashes[:n]]),
    )

    spend = ["--tx-in", txid(99)]
    pay = ["--tx-out", address + "+1000000"]
    labels = store(f"labels{n}", {str(i): i for i in range(n)})
    metadata = ["--json-metadata-no-schema", "--metadata-json-file", labels]

    def tx(name, more, theirs=None, spend=spend + pay):
        """`theirs` for the options that cardano-cli takes in another form."""
        command = ["transaction", "build-raw", *spend, "--fee", "200000"]
        return case(name, n, ["conway", *command, *(theirs or more)], [*command, *more])

    tx("metadata labels", metadata)
    # The list and the map inside a value have a length at any size.
    for kind, value in (("list", list(range(n))), ("map", {f"k{i:02}": i for i in range(n)})):
        file = store(f"{kind}{n}", {"1": value})
        tx(f"metadata {kind}", ["--json-metadata-no-schema", "--metadata-json-file", file])

    def sub(name, more, spend=spend + pay):
        return case("sub-transaction, " + name, n, ["dijkstra", "sub-transaction", "build-raw", *spend, *more])

    inputs = [txid(i) for i in range(n)]
    outputs = times("--tx-out", [f"{address}+{1000000 + i}" for i in range(n)])
    tx("inputs", [], spend=times("--tx-in", inputs) + pay)
    tx("outputs", [], spend=spend + outputs)
    tx("collateral", times("--tx-in-collateral", inputs))
    tx("reference inputs", times("--read-only-tx-in-reference", inputs))
    tx("required signers", times("--required-signer-hash", hashes[:n]))
    sub("inputs", [], times("--tx-in", inputs) + pay)
    sub("inputs, canonical", ["--out-canonical-cbor"], times("--tx-in", inputs) + pay)
    sub("reference inputs", times("--read-only-tx-in-reference", inputs))
    sub("outputs", [], spend + outputs)
    sub("guards", times("--guard-key-hash", hashes[:n]))
    withdrawals = times("--withdrawal", [f"{a}+{i + 1}" for i, a in enumerate(accounts[:n])])
    tx("withdrawals", withdrawals)
    sub("withdrawals", withdrawals)
    names = [(f"{policies[0]}.{i:04x}", i + 1) for i in range(n)]
    many = [(f"{policies[i]}.aa", i + 1) for i in range(n)]
    for what, assets, scripts in (("asset names", names, 1), ("policies", many, n)):
        value = "+".join(f"{quantity} {asset}" for asset, quantity in assets)
        paying = spend + ["--tx-out", f"{address}+2000000+{value}"]
        tx(what, [], spend=paying)
        sub(what, [], paying)
        # dugite-cli takes no minting script here, so only the bodies are the same.
        theirs = ["--mint", value] + times("--mint-script-file", [f"n{i}.json" for i in range(scripts)])
        tx(f"minted {what}", times("--mint", [f"{a}+{q}" for a, q in assets]), theirs)
        CASES[-1]["body_only"] = True

    register = ["conway", "stake-address", "registration-certificate", "--key-reg-deposit-amt", "2000000"]
    certificates = [
        made(f"c{i}.cert", [*register, "--stake-verification-key-file", owners[i]]) for i in range(n)
    ]
    tx("certificates", times("--certificate-file", certificates))
    sub("certificates", times("--certificate-file", certificates))
    for what in ("owners", "relays"):
        name = f"pool-{what}{n}.cert"
        cbor = next(c["cborHex"] for c in CASES if c["name"] == f"pool {what} {n}")
        store(name, {"type": "CertificateConway", "description": "", "cborHex": cbor})
        sub(f"a pool with that many {what}", ["--certificate-file", name])

    proposals, actions, voters = [], [], []
    for i in range(n):
        action = ["conway", "governance", "action", "create-info", "--testnet", "--governance-action-deposit", "1"]
        action += ["--deposit-return-stake-verification-key-file", owners[i], "--anchor-url", "a", "--anchor-data-hash", ANCHOR]
        proposals.append(made(f"info{i}", action))
        for files, name, action, voter in ((actions, "action", i, 0), (voters, "voter", 0, i)):
            vote = ["conway", "governance", "vote", "create", "--yes", "--governance-action-tx-id", raw(6, action).hex()]
            vote += ["--governance-action-index", "0", "--drep-key-hash", hashes[voter]]
            files.append(made(f"{name}{i}", vote))
    tx("proposals", times("--proposal-file", proposals))
    tx("actions voted on", times("--vote-file", actions))
    tx("voters", times("--vote-file", voters))
    file = store(f"all{n}", {"type": "all", "scripts": [FILES[f"n{i}.json"] for i in range(n)]})
    tx("signatures in a reference script", [], spend=spend + pay + ["--tx-out-reference-script-file", file])
    made("body", ["conway", "transaction", "build-raw", *spend, *pay, "--fee", "200000"])
    signing = times("--signing-key-file", signers[:n])
    sign = ["transaction", "sign", "--tx-body-file", "body", *signing]
    case("signatures", n, ["conway", *sign], sign)

    run(["dijkstra", "sub-transaction", "build-raw", *spend, *pay, "--out-file", "unsigned"])
    with open("unsigned") as file:
        store("unsigned", json.load(file))
    case("sub-transaction, signatures", n, ["dijkstra", "sub-transaction", "sign", "--sub-tx-file", "unsigned", *signing])

print('{"cardano_cli": ' + json.dumps(run(["--version"]).replace("\n", ", ")) + ',\n"files": {')
print(",\n".join(json.dumps(k) + ": " + json.dumps(v) for k, v in FILES.items()) + '},\n"cases": [')
print(",\n".join(json.dumps(c) for c in CASES) + "]}")
