#!/usr/bin/env python3
"""Records the transactions that `build-raw` of cardano-cli writes, without an era those of Conway.

    python3 gen.py <cardano-cli 11.7.0.0> ../script_witnesses/cases.txt > ../script_witnesses/cardano-cli-11.7.json
    python3 gen.py <cardano-cli 11.7.0.0> ../tx_fields/cases.txt > ../tx_fields/cardano-cli-11.7.json
    python3 gen.py <cardano-cli 12.0.0.0> ../dijkstra_scripts/transaction.txt dijkstra transaction \
        > ../dijkstra_scripts/transaction.json
    python3 gen.py <cardano-cli 12.0.0.0> ../dijkstra_scripts/sub-transaction.txt dijkstra \
        sub-transaction > ../dijkstra_scripts/sub-transaction.json

No node is needed. A line of `cases.txt` is a command line in the shorthand that `../README.md`
explains, and becomes the `name` of its case. The scripts, certificates, votes, proposals and keys
are made here; the key files of each type are those of `../key_types`.
"""

import hashlib
import json
import pathlib
import re
import subprocess
import sys
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
PARAMS = HERE.parent.parent / "golden/tx-set-encoding/pp.json"
KEY_TYPES = HERE.parent / "key_types/cardano-cli-11.7.json"
DIJKSTRA = HERE.parent / "dijkstra_transaction/cardano-cli-12.json"
COMMAND = sys.argv[3:] or ["conway", "transaction"]
IS_SUB = COMMAND[1] == "sub-transaction"
# What a case has behind its options if it has no `@@`.
INPUTS = "--tx-in Ia#0" + ("" if IS_SUB else " --tx-in-collateral I0#0")

# --- The files of the cases ---

FILES = {}  # name: text
BINARY = {"c1": "01", "cl": "8101", "ci": "9f01ff", "cx": "0101"}  # name: hex
KEY, POOL = "66" * 28, "77" * 28


def envelope(name, kind, cbor):
    FILES[name] = json.dumps({"type": kind, "description": "", "cborHex": cbor})


def script_hash(language, script):
    return hashlib.blake2b(bytes([language]) + bytes.fromhex(script), digest_size=28).hexdigest()


HASHES = {}
for language, (name, script) in enumerate(
    (("s0", "46010000222499"), ("s1", "46010000222499"), ("s2", "450101002499"), ("s3", "450101002499")), 1
):
    HASHES[name] = script_hash(language, script)
    envelope(name, f"PlutusScriptV{language}", f"{0x40 + len(script) // 2:02x}{script}")
SIGNED_BY = "8200581c" + "42" * 28
for name, script, cbor in (
    ("n1", {"type": "sig", "keyHash": "42" * 28}, SIGNED_BY),
    ("n2", {"type": "all", "scripts": []}, "820180"),
    ("n3", {"type": "after", "slot": 7}, "820407"),
):
    HASHES[name] = script_hash(0, cbor)
    FILES[name] = json.dumps(script)
envelope("ne", "SimpleScript", SIGNED_BY)
FILES["j1"] = '{"int": 1}'
FILES["j2"] = '{"int": 2}'


def credential(who):
    return "8200581c" + KEY if who == "k" else "8201581c" + HASHES[who]


def certificate(name, cbor):
    envelope(name, "Certificate", cbor)


for who in ("s1", "s2", "s3", "n1", "k"):
    certificate(f"reg-{who}", "8307" + credential(who) + "1a001e8480")
    certificate(f"unreg-{who}", "8308" + credential(who) + "1a001e8480")
    certificate(f"oldreg-{who}", "8200" + credential(who))
S2 = credential("s2")
certificate("drep-s2", "8410" + S2 + "1a001e8480f6")
certificate("hot-s2", "830e" + S2 + credential("k"))

COMMITTEE, DREP_KEY, DREP_SCRIPT, STAKE_POOL = 1, 2, 3, 4


def votes(name, *voters):
    """A voter is its tag, its hash, the index of the action and the vote."""
    cbor = f"a{len(voters)}"
    for tag, who, index, vote in voters:
        cbor += f"82{tag:02x}581c{who}a1825820{'ab' * 32}{index:02x}82{vote:02x}f6"
    envelope(name, "Governance voting procedures", cbor)


for who in ("s3", "s2", "s1", "n1"):
    votes(f"vd-{who}", (DREP_SCRIPT, HASHES[who], 1, 1))
    votes(f"vd0-{who}", (DREP_SCRIPT, HASHES[who], 0, 1))
    votes(f"vc-{who}", (COMMITTEE, HASHES[who], 1, 0))
votes("vk", (DREP_KEY, KEY, 1, 1))
votes("vp", (STAKE_POOL, KEY, 1, 2))
votes("vtwo", (DREP_SCRIPT, HASHES["s2"], 1, 1), (DREP_SCRIPT, HASHES["n1"], 1, 1))

ACCOUNT = "581de0" + KEY


def proposal(name, action):
    anchor = "8268" + b"a.b/////".hex() + "5820" + "5a" * 32
    envelope(name, "Governance proposal", "841b000000174876e800" + ACCOUNT + action + anchor)


proposal("pi", "8106")
for who in ("s3", "s2", "s1", "n1"):
    proposal(f"pt-{who}", "8302a1" + ACCOUNT + "05581c" + HASHES[who])
proposal("pt0", "8302a1" + ACCOUNT + "05f6")
envelope("skey", "PaymentSigningKeyShelley_ed25519", "5820" + "42" * 32)
envelope("vkey", "PaymentVerificationKeyShelley_ed25519", "5820" + "42" * 32)
FILES["m1"] = '{"1": 5}'
FILES["m2"] = '{"1": {"bb": 1, "c": 2}}'
# One certificate of each kind, by its tag. That of tag 4 has no credential.
for tag, cbor in {
    1: "8201" + S2,
    2: "8302" + S2 + "581c" + POOL,
    4: "8304581c" + POOL + "05",
    7: "8307" + S2 + "05",
    8: "8308" + S2 + "05",
    9: "8309" + S2 + "8102",
    10: "840a" + S2 + "581c" + POOL + "8102",
    11: "840b" + S2 + "581c" + POOL + "05",
    12: "840c" + S2 + "810205",
    13: "850d" + S2 + "581c" + POOL + "810205",
    14: "830e" + S2 + credential("k"),
    15: "830f" + S2 + "f6",
    16: "8410" + S2 + "05f6",
    17: "8311" + S2 + "05",
    18: "8312" + S2 + "f6",
}.items():
    certificate(f"ct{tag}", cbor)
votes("vrev", (DREP_KEY, KEY, 1, 1), (DREP_SCRIPT, HASHES["s1"], 1, 1))
votes("vrev2", (DREP_SCRIPT, HASHES["s1"], 1, 1), (DREP_SCRIPT, HASHES["s2"], 1, 1))
envelope("bad", "PlutusScriptV2", "4746010000222400")
for name, cbor in json.loads(KEY_TYPES.read_text())["keys"].items():
    envelope(name, name, cbor)

# --- The shorthand ---


def bech32(prefix, data):
    letters = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"
    bits = "".join(f"{byte:08b}" for byte in data)
    bits += "0" * (-len(bits) % 5)
    values = [int(bits[at : at + 5], 2) for at in range(0, len(bits), 5)]
    check = 1
    expanded = [ord(c) >> 5 for c in prefix] + [0] + [ord(c) & 31 for c in prefix]
    for value in expanded + values + [0] * 6:
        top = check >> 25
        check = (check & 0x1FFFFFF) << 5 ^ value
        for bit, part in enumerate((0x3B6A57B2, 0x26508E6D, 0x1EA119FA, 0x3D4233DD, 0x2A1462B3)):
            check ^= part if top >> bit & 1 else 0
    values += [(check ^ 1) >> 5 * (5 - at) & 31 for at in range(6)]
    return prefix + "1" + "".join(letters[value] for value in values)


SHORT = {f"H:{who}": hashed for who, hashed in HASHES.items()}
for who, hashed in [*HASHES.items(), ("k", KEY)]:
    by_key = who == "k"
    SHORT[f"R:{who}"] = bech32("stake_test", bytes.fromhex(("e0" if by_key else "f0") + hashed))
    SHORT[f"A:{who}"] = bech32("addr_test", bytes.fromhex(("60" if by_key else "70") + hashed))
SHORT.update({f"I{digit}#": digit * 64 + "#" for digit in "abcdef0"})
SHORT.update({f"K:{digit}": digit * 56 for digit in "0123456789abcdef"})
SHORT.update({"~": " ", "|t": "\t", "|n": "\n"})


def expand(line):
    """The arguments, and whether the command gets the protocol parameters."""
    with_params = "##" not in line
    options, separator, inputs = line.replace("##", "").partition("@@")
    fee = "" if IS_SUB or "--fee" in options else " --fee 5"
    args = f"{options} {inputs if separator else INPUTS}{fee}".split()
    for short, long in SHORT.items():
        args = [arg.replace(short, long) for arg in args]
    return args, with_params


# --- The recording ---


def reason(stderr):
    """The first line of the message, or the first two if it is about the command line.

    For a script that does not decode it has a memory address, another one in each run.
    """
    stderr = re.sub("0x[0-9a-f]{16}", "0x<address>", stderr)
    lines = [line.strip() for line in stderr.splitlines()]
    lines = [line for line in lines if line and not line.startswith("Command failed")]
    return " ".join(lines[: 1 if lines[0].startswith("Error") else 2])[:200]


def record(cardano_cli, folder, line):
    args, with_params = expand(line)
    command = [cardano_cli, *COMMAND, "build-raw", *args]
    if with_params:
        command += ["--protocol-params-file", "params"]
    out = folder / "tx"
    out.unlink(missing_ok=True)
    done = subprocess.run([*command, "--out-file", "tx"], cwd=folder, capture_output=True, text=True)
    case = {"name": line, "args": args, "tx": None}
    if done.returncode == 0:
        case["tx"] = json.loads(out.read_text())["cborHex"]
    else:
        assert done.returncode == 1 and not out.exists(), (line, done)
        case["error"] = reason(done.stderr)
        assert str(folder) not in case["error"], case
    if not with_params:
        case["without_params"] = True
    follow_up(cardano_cli, folder, case)
    return case


def hashed(path):
    """The hash of the CBOR in a file, or None if cardano-cli refused to write it."""
    if not path.exists():
        return None
    cbor = json.loads(path.read_text())["cborHex"]
    path.unlink()
    return hashlib.blake2b(bytes.fromhex(cbor), digest_size=32).hexdigest()


def follow_up(cardano_cli, folder, case):
    """What cardano-cli makes of the transaction that it has written."""
    if case["tx"] is None or COMMAND[0] != "dijkstra":
        return

    def run(*args):
        command = [cardano_cli, *args]
        return subprocess.run(command, cwd=folder, capture_output=True, text=True).stdout.strip()

    if not IS_SUB:
        fee = "--protocol-params-file params --witness-count 1 --output-text".split()
        printed = run(*COMMAND, "calculate-min-fee", "--tx-body-file", "tx", *fee)
        case["fee"] = int(printed.removesuffix(" Lovelace"))
        return
    sign = "--sub-tx-file tx --signing-key-file skey --out-file signed".split()
    run(*COMMAND, "sign", *sign)
    outer = f"--tx-in {'f' * 64}#0 --fee 5 --signed-sub-tx-file signed --out-file".split()
    outer = ["dijkstra", "transaction", "build-raw", *outer]
    run(*outer, "outer")
    run(*outer, "canonical", "--out-canonical-cbor")
    for name in ("signed", "outer", "canonical"):
        case[name] = hashed(folder / name)


def main():
    cardano_cli = str(pathlib.Path(sys.argv[1]).resolve())
    lines = pathlib.Path(sys.argv[2]).read_text().splitlines()
    with tempfile.TemporaryDirectory() as name:
        folder = pathlib.Path(name).resolve()
        params = PARAMS.read_text()
        if COMMAND[0] == "dijkstra":
            params = json.dumps(json.loads(DIJKSTRA.read_text())["files"]["pp.json"])
        (folder / "params").write_text(params)
        for name, text in FILES.items():
            (folder / name).write_text(text)
        for name, data in BINARY.items():
            (folder / name).write_bytes(bytes.fromhex(data))
        version = subprocess.run([cardano_cli, "--version"], capture_output=True, text=True, check=True)
        cases = [record(cardano_cli, folder, line) for line in lines]
    used = {arg for case in cases for arg in case["args"]}
    if IS_SUB:
        used.add("skey")
    files = {name: text for name, text in FILES.items() if name in used}
    binary = {name: data for name, data in BINARY.items() if name in used}
    print('{\n "cardano_cli": ' + json.dumps(" ".join(version.stdout.split())) + ",")
    print(' "files": ' + json.dumps(files, indent=1) + ",")
    print(' "binary_files": ' + json.dumps(binary) + ',\n "cases": [')
    print(",\n".join("  " + json.dumps(case) for case in cases) + "\n ]\n}")


main()
