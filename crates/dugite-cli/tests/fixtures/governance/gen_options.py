#!/usr/bin/env python3
"""Asks cardano-cli 11.7 and 12 which options `governance action` and `governance vote` have, and what
they write for the command lines below.

    gen_options.py <cardano-cli 11.7> <cardano-cli 12> > options.json

`help` has the options of each command with their value names. `lines` has the text that was written
for a command line, or null if it was refused: under "all" if the versions and eras agree. URL is a
local server that answers with the text ANSWER.
"""
import hashlib
import http.server
import json
import pathlib
import re
import subprocess
import sys
import tempfile
import threading

CLIS = {"11.7": sys.argv[1], "12": sys.argv[2]}
ERAS = ("conway", "dijkstra")
CHARS = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"
ANSWER = b"anchor\n"


def bech32(prefix, data):
    def checksum(values):
        check = 1
        for value in values:
            top = check >> 25
            check = (check & 0x1FFFFFF) << 5 ^ value
            for i, part in enumerate((0x3B6A57B2, 0x26508E6D, 0x1EA119FA, 0x3D4233DD, 0x2A1462B3)):
                check ^= part if top >> i & 1 else 0
        return check

    bits = "".join(f"{byte:08b}" for byte in data)
    bits += "0" * (-len(bits) % 5)
    words = [int(bits[i : i + 5], 2) for i in range(0, len(bits), 5)]
    head = [ord(c) >> 5 for c in prefix] + [0] + [ord(c) & 31 for c in prefix]
    check = checksum(head + words + [0] * 6) ^ 1
    words += [check >> 5 * (5 - i) & 31 for i in range(6)]
    return prefix + "1" + "".join(CHARS[word] for word in words)


def envelope(kind, byte):
    return json.dumps({"type": kind, "description": "", "cborHex": "5820" + f"{byte:02x}" * 32})


KEY = "5a" * 28
RAW = bytes.fromhex(KEY)
VKEY = bytes([0x42]) * 32
HASH = "ab" * 32
TEST, MAIN = bech32("stake_test", b"\xe0" + RAW), bech32("stake", b"\xe1" + RAW)
SCRIPT = bech32("stake_test", b"\xf0" + RAW)
PAYMENT = bech32("addr_test", b"\x60" + RAW)
NATIVE = {"type": "all", "scripts": [{"type": "sig", "keyHash": KEY}]}
FILES = {
    "stake": envelope("StakeVerificationKeyShelley_ed25519", 0x42),
    "drep": envelope("DRepVerificationKey_ed25519", 0x43),
    "pool": envelope("StakePoolVerificationKey_ed25519", 0x44),
    "hot": envelope("ConstitutionalCommitteeHotVerificationKey_ed25519", 0x45),
    "cold": envelope("ConstitutionalCommitteeColdVerificationKey_ed25519", 0x46),
    "script": json.dumps(NATIVE),
    "plutus": json.dumps({"type": "PlutusScriptV3", "description": "", "cborHex": "4746010000222499"}),
    "models": '{"PlutusV1": [1, 2], "PlutusV3": [3, -4]}',
    "models4": '{"PlutusV4": [1, 2]}',
    "models-wrapped": '{"costModels": {"PlutusV1": [1, 2]}}',
    "models-none": "{}",
    "models-other": '{"PlutusV1": [1], "PlutusV9": [1]}',
    "models-bad": '{"PlutusV1": 7}',
}
ANCHOR = f"--anchor-url http://a --anchor-data-hash {HASH}"
DEPOSIT = "--governance-action-deposit 7"
RETURN = f"--deposit-return-stake-address {TEST}"
BASE = f"--testnet {DEPOSIT} {RETURN} {ANCHOR}"
PREV = f"--prev-governance-action-tx-id {'cd' * 32} --prev-governance-action-index 3"
CONSTITUTION = f"--constitution-url http://c --constitution-hash {HASH}"
FORK = "--protocol-major-version 11 --protocol-minor-version 0"
VOTE = f"--governance-action-tx-id {'cd' * 32} --governance-action-index 3"
DREP = "--drep-verification-key-file drep"
INFO, UPDATE = "action create-info", "action create-protocol-parameters-update"
COMMITTEE, WITHDRAWAL = "action update-committee", "action create-treasury-withdrawal"
HARD_FORK = "action create-hardfork"
FUND = "--funds-receiving-stake"
RIGHT = hashlib.blake2b(ANSWER, digest_size=32).hexdigest()

stake = lambda prefix: [
    f"{prefix}-verification-key {VKEY.hex()}",
    f"{prefix}-verification-key {bech32('stake_vk', VKEY)}",
    f"{prefix}-verification-key-file stake",
    f"{prefix}-key-hash {KEY}",
    f"{prefix}-script-file script",
    f"{prefix}-script-file plutus",
    f"{prefix}-address {TEST}",
    f"{prefix}-address {MAIN}",
    f"{prefix}-address {SCRIPT}",
    f"{prefix}-address {PAYMENT}",
    f"{prefix}-key-hash {bech32('stake_vkh', RAW)}",
    f"{prefix}-verification-key-file drep",
]
member = lambda byte, prefix, epoch: f"--add-cc-cold-{prefix} {byte * 28} --epoch {epoch}"
LINES = [
    f"{INFO} {network} {DEPOSIT} {choice} {ANCHOR}"
    for network in ("--testnet", "--mainnet")
    for choice in stake("--deposit-return-stake")
]
LINES += [
    f"{INFO} {DEPOSIT} {RETURN} {ANCHOR}",
    f"{INFO} --testnet --mainnet {DEPOSIT} {RETURN} {ANCHOR}",
    f"{INFO} --testnet {DEPOSIT} {ANCHOR}",
    f"{INFO} {BASE} --deposit-return-stake-key-hash {KEY}",
    f"{INFO} {BASE} {DEPOSIT}",
    f"{INFO} --testnet {RETURN} {ANCHOR}",
    f"{INFO} --testnet {DEPOSIT} {RETURN} --anchor-url http://a",
    f"{INFO} {BASE} {PREV}",
]
LINES += [
    f"{INFO} --testnet --governance-action-deposit {amount} {RETURN} {ANCHOR}"
    for amount in ("0", "007", "18446744073709551615", "18446744073709551616", "+7", "1.0", "1e3", "7x")
]
LINES += [
    f"{INFO} --testnet {DEPOSIT} {RETURN} --anchor-url http://{'a' * n} --anchor-data-hash {HASH}"
    for n in (57, 58, 121, 122, 300)
]
LINES += [
    f"{INFO} --testnet {DEPOSIT} {RETURN} --anchor-url {url} --anchor-data-hash {hash_}"
    for url, hash_ in [
        ("http://\u00e9", HASH),
        ("http://a", HASH.upper()),
        ("http://a", HASH[2:]),
        ("http://a", "zz" * 32),
    ]
]
LINES += [
    f"{command} {BASE} {more}{prev}"
    for command, more in [
        ("action create-no-confidence", ""),
        ("action create-constitution", CONSTITUTION),
        ("action create-constitution", f"{CONSTITUTION} --constitution-script-hash {KEY}"),
        (COMMITTEE, "--threshold 1/2"),
        (HARD_FORK, FORK),
        (UPDATE, "--max-tx-size 1"),
        (UPDATE, f"--max-tx-size 1 --constitution-script-hash {KEY}"),
    ]
    for prev in ("", " " + PREV, f" --prev-governance-action-tx-id {'cd' * 32}", " --prev-governance-action-index 3")
]
LINES += [
    f"action create-no-confidence {BASE} --prev-governance-action-tx-id {tx} --prev-governance-action-index {index}"
    for tx, index in [("cd" * 32, "65535"), ("cd" * 32, "65536"), ("cd" * 31, "0"), ("CD" * 32, "00")]
]
LINES += [
    f"{HARD_FORK} {BASE} --protocol-major-version {major} --protocol-minor-version {minor}"
    for major, minor in [("12", "0"), ("13", "0"), ("14", "0"), ("0", "0"), ("99", "0"), ("11", "4294967295"), ("11", "4294967296")]
]
LINES += [f"{HARD_FORK} {BASE} --protocol-major-version 11"]
LINES += [
    f"{COMMITTEE} {BASE} --threshold {threshold}"
    for threshold in ("2/3", "4/6", "0.5", "5e-1", "0", "1", "3/2", "1/0", "1.5", ".5", "x")
]
LINES += [
    f"{COMMITTEE} {BASE} --threshold 1/2 {members}"
    for members in [
        "--add-cc-cold-verification-key-file cold --epoch 5",
        f"--add-cc-cold-verification-key {VKEY.hex()} --epoch 5",
        f"--add-cc-cold-verification-key {bech32('cc_cold_vk', VKEY)} --epoch 5",
        f"--add-cc-cold-verification-key-hash {bech32('cc_cold', RAW)} --epoch 5",
        member("6b", "script-hash", 5),
        " ".join([member("6b", "verification-key-hash", 5), member("11", "script-hash", 6), member("22", "verification-key-hash", 7)]),
        " ".join([member("6b", "verification-key-hash", 5), member("6b", "verification-key-hash", 6)]),
        " ".join([member("6b", "verification-key-hash", 6), member("6b", "script-hash", 5)]),
        f"--add-cc-cold-script-hash {'66' * 28} --add-cc-cold-verification-key-hash {'11' * 28} --epoch 1 --epoch 2",
        f"--epoch 1 --add-cc-cold-script-hash {'66' * 28} --add-cc-cold-verification-key-hash {'11' * 28} --epoch 2",
        f"--add-cc-cold-script-hash {'66' * 28}",
        "--epoch 5",
        f"{member('66', 'script-hash', 5)} --add-cc-cold-verification-key-hash {'11' * 28}",
        member("6b", "script-hash", 18446744073709551615),
        member("6b", "script-hash", 18446744073709551616),
        member("6b", "script-hash", "x"),
        "--remove-cc-cold-verification-key-file cold",
        f"--remove-cc-cold-verification-key {VKEY.hex()}",
        f"--remove-cc-cold-script-hash {'66' * 28} --remove-cc-cold-verification-key-hash {'77' * 28} "
        f"--remove-cc-cold-script-hash {'55' * 28} --remove-cc-cold-script-hash {'66' * 28}",
        f"--remove-cc-cold-verification-key-hash {KEY} {member('5a', 'verification-key-hash', 5)}",
        " ".join(f"--remove-cc-cold-script-hash {i:02x}{'00' * 27}" for i in range(24)),
    ]
]
LINES += [
    f"{WITHDRAWAL} {network} {DEPOSIT} {RETURN} {ANCHOR} {choice} --transfer 5"
    for network in ("--testnet", "--mainnet")
    for choice in stake(FUND)
]
LINES += [
    f"{WITHDRAWAL} {BASE} {funds}"
    for funds in [
        "",
        f"{FUND}-key-hash {KEY}",
        "--transfer 5",
        f"{FUND}-key-hash {KEY} --transfer 5 --constitution-script-hash {KEY}",
        f"{FUND}-key-hash {KEY} --transfer 5 {FUND}-key-hash {'11' * 28} --transfer 6 {FUND}-script-file script --transfer 7",
        f"{FUND}-key-hash {KEY} --transfer 5 {FUND}-address {TEST} --transfer 6",
        f"{FUND}-key-hash {KEY} --transfer 0",
        f"{FUND}-key-hash {KEY} {FUND}-key-hash {'11' * 28} --transfer 1 --transfer 2",
        f"--transfer 1 {FUND}-key-hash {KEY} --transfer 2 {FUND}-key-hash {'11' * 28}",
        f"{FUND}-key-hash {KEY} --transfer 18446744073709551616",
    ]
]
WHOLE = {
    64: "min-fee-linear min-fee-constant key-reg-deposit-amt pool-reg-deposit min-pool-cost utxo-cost-per-byte "
    "new-governance-action-deposit drep-deposit ref-inputs-cost-per-multi-asset-byte "
    "ref-inputs-cost-per-datum-byte ref-inputs-cost-per-multi-asset-policy",
    32: "max-block-body-size max-tx-size pool-retirement-epoch-interval max-value-size committee-term-length "
    "governance-action-lifetime drep-activity max-ref-script-size-per-block max-ref-script-size-per-tx "
    "ref-script-cost-stride leios-announcement-period-length leios-vote-period-length "
    "leios-diffusion-period-length max-endorser-block-references-size max-endorser-block-txs-size "
    "max-ref-script-size-per-endorser-block peras-min-candidate-block-age peras-bootstrap-round",
    16: "max-block-header-size number-of-pools collateral-percent max-collateral-inputs min-committee-size "
    "leios-committee-size peras-cert-boost peras-target-committee-size",
}
RATIONAL = (
    "pool-influence treasury-expansion monetary-expansion ref-script-cost-per-byte ref-script-cost-multiplier "
    "min-pool-margin max-pledge-leverage leios-quorum-stake-threshold peras-healing-factor "
    "peras-quorum-threshold-safety-margin"
)
UNITS = "max-tx-execution-units max-block-execution-units max-endorser-block-execution-units"
CHANGES = [
    f"--{name} {value}"
    for bits, names in WHOLE.items()
    for name in names.split()
    for value in ("0", "07", 2**bits - 1, 2**bits)
]
CHANGES += [
    f"--{name} {value}" for name in RATIONAL.split() for value in ("0", "0.25", "2/8", "1", "1.5", "3/2", "1/0", "x")
]
CHANGES += [
    f"--{name} {value}"
    for name in UNITS.split()
    for value in ("(1,2)", "( 3 , 4 )", "1,2", "(1)", "(1,9223372036854775807)", "(9223372036854775808,1)", "(1,18446744073709551616)")
]
pool = [f"--pool-voting-threshold-{name}" for name in "motion-no-confidence committee-normal committee-no-confidence hard-fork-initiation pp-security-group".split()]
drep = [f"--drep-voting-threshold-{name}" for name in "motion-no-confidence committee-normal committee-no-confidence update-to-constitution hard-fork-initiation pp-network-group pp-economic-group pp-technical-group pp-governance-group treasury-withdrawal".split()]
fractions = lambda names: " ".join(f"{name} 0.{i + 11}" for i, name in enumerate(names))
CHANGES += [
    "",
    fractions(pool),
    fractions(pool[::-1]),
    fractions(pool[1:]),
    fractions(pool[1:]) + f" {pool[0]} 1.1",
    fractions(drep),
    fractions(drep[:-1]),
    "--price-execution-steps 1/4 --price-execution-memory 2.5",
    "--price-execution-steps 1/4",
    "--price-execution-memory 1/4",
    "--no-max-pledge-leverage",
    "--no-max-pledge-leverage --max-pledge-leverage 1",
    "--no-peras-bootstrap-round",
    "--no-peras-bootstrap-round --peras-bootstrap-round 1",
    "--max-tx-size 1 --max-tx-size 2",
    "--max-tx-size 3 --drep-activity 4 --min-fee-linear 5 --cost-model-file models",
]
CHANGES += [f"--cost-model-file {name}" for name in FILES if name.startswith("models")]
LINES += [f"{UPDATE} {BASE} {change}" for change in CHANGES]
LINES += [f"vote create {choice} {VOTE} {DREP}" for choice in ("--yes", "--no", "--abstain", "", "--yes --no", "--yes --yes")]
LINES += [
    f"vote create --yes {VOTE} {voter}"
    for voter in [
        "",
        f"--drep-verification-key {VKEY.hex()}",
        f"--drep-verification-key {bech32('drep_vk', VKEY)}",
        f"--drep-key-hash {KEY}",
        f"--drep-key-hash {bech32('drep', RAW)}",
        f"--drep-script-hash {KEY}",
        f"--drep-script-hash {bech32('drep_script', RAW)}",
        f"--stake-pool-verification-key {VKEY.hex()}",
        f"--stake-pool-verification-key {bech32('pool_vk', VKEY)}",
        f"--stake-pool-verification-extended-key {(VKEY * 2).hex()}",
        f"--stake-pool-verification-extended-key {bech32('pool_xvk', VKEY * 2)}",
        "--cold-verification-key-file pool",
        "--cold-verification-key-file cold",
        f"--stake-pool-id {KEY}",
        f"--stake-pool-id {bech32('pool', RAW)}",
        f"--cc-hot-verification-key {VKEY.hex()}",
        "--cc-hot-verification-key-file hot",
        f"--cc-hot-key-hash {KEY}",
        f"--cc-hot-script-hash {KEY}",
        f"--cc-hot-script-hash {KEY} --drep-key-hash {KEY}",
        f"{DREP} {ANCHOR}",
        f"{DREP} --anchor-url http://a",
        f"{DREP} --anchor-data-hash {HASH}",
        f"{DREP} --check-anchor-data-hash",
        f"{DREP} --check-anchor-data",
    ]
]
LINES += [
    f"vote create --yes --governance-action-tx-id {tx} --governance-action-index {index} {DREP}"
    for tx, index in [("cd" * 32, "65535"), ("cd" * 32, "65536"), ("cd" * 31, "0"), (f"{'cd' * 32}#1", "0")]
]
LINES += [
    line
    for hash_ in (RIGHT, HASH)
    for line in [
        f"{INFO} --testnet {DEPOSIT} {RETURN} --anchor-url URL --anchor-data-hash {hash_} --check-anchor-data",
        f"action create-constitution {BASE} --constitution-url URL --constitution-hash {hash_} --check-constitution-hash",
        f"vote create --no {VOTE} {DREP} --anchor-url URL --anchor-data-hash {hash_} --check-anchor-data-hash",
    ]
]
LINES += [f"{INFO} --testnet {DEPOSIT} {RETURN} --anchor-url file:///dev/null --anchor-data-hash {HASH} --check-anchor-data"]


class Server(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(ANSWER)

    def log_message(self, *_):
        pass


def split(line):
    """At spaces, but `( 3 , 4 )` is one argument."""
    return re.findall(r"\([^)]*\)|\S+", line)


def options(cli, era, command):
    text = subprocess.run([cli, era, "governance", *command.split(), "--help"], capture_output=True, text=True).stdout
    usage = " ".join(text.split("Usage:")[1].split("\n\n")[0].split())
    found = re.findall(r"(--[a-z0-9-]+)(?: (\(INT, INT\)|[A-Z][A-Z0-9_]*))?", usage)
    return {name: value for name, value in found}


def agreed(results):
    return {"all": next(iter(results.values()))} if len(set(map(json.dumps, results.values()))) == 1 else results


def main():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Server)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}"
    commands = "constitution info no-confidence protocol-parameters-update treasury-withdrawal hardfork".split()
    commands = ["action update-committee", "action view", "vote create", "vote view"] + [f"action create-{c}" for c in commands]
    result = {"answer": ANSWER.decode(), "files": FILES, "help": {}, "lines": []}
    for command in commands:
        result["help"][command] = agreed(
            {f"{v} {era}": options(cli, era, command) for v, cli in CLIS.items() for era in ERAS}
        )
    with tempfile.TemporaryDirectory() as folder:
        folder = pathlib.Path(folder)
        for name, text in FILES.items():
            (folder / name).write_text(text)
        for line in dict.fromkeys(" ".join(split(line)) for line in LINES):
            results = {}
            for version, cli in CLIS.items():
                for era in ERAS:
                    out = folder / "out"
                    out.unlink(missing_ok=True)
                    args = [arg.replace("URL", url) for arg in split(line)]
                    args = [cli, era, "governance", *args, "--out-file", "out"]
                    done = subprocess.run(args, cwd=folder, capture_output=True, text=True)
                    ok = done.returncode == 0
                    # An error in a value can come when the file is there already, still empty.
                    assert done.stdout == "" and (ok or not out.exists() or not out.read_text()), line
                    text = json.loads(out.read_text()) if ok else None
                    if ok:
                        server_url = url.encode().hex()
                        head = f"{0x60 | len(url):02x}" if len(url) < 24 else f"78{len(url):02x}"
                        text["cborHex"] = text["cborHex"].replace(head + server_url, "<URL>")
                    results[f"{version} {era}"] = text and [text["type"], text["description"], text["cborHex"]]
            result["lines"].append({"args": line, "written": agreed(results)})
    print(json.dumps(result, indent=1, ensure_ascii=False))


main()
