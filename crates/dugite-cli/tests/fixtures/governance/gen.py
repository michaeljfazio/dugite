#!/usr/bin/env python3
"""Asks cardano-cli 12 to write and to show governance actions and votes.

    gen.py <cardano-cli> > cardano-cli-12.json

`create` are command lines with dugite-cli's names of the options, and the file that cardano-cli
wrote for the same with its own names. `view` are files, and what cardano-cli printed for them.
"""
import json
import pathlib
import subprocess
import sys
import tempfile

HERE = pathlib.Path(__file__).parent
CLI = str(pathlib.Path(sys.argv[1]).resolve())
STAKE = "stake_test1ur55dhntvdx5jm7rzpvq4033h5es5c4aua2s5n94gumz7pc46nzch"
MAIN = "stake1u808nz5gxf24vj7d7x59xuzf6yux39232ev8zq0x2mju2zgu5mvph"
HASH, KEY = "ab" * 32, "5a" * 28
ANCHOR = f"--anchor-url http://a --anchor-data-hash {HASH}"
BASE = f"{ANCHOR} --deposit 7 --return-addr {STAKE}"
PREV = f"--prev-governance-action-tx-id {'cd' * 32} --prev-governance-action-index 3"
VOTE = f"--governance-action-tx-id {'cd' * 32} --governance-action-index 3"
FILES = {
    "stake": ("StakeVerificationKeyShelley_ed25519", "5820" + "42" * 32),
    "drep": ("DRepVerificationKey_ed25519", "5820" + "43" * 32),
    "pool": ("StakePoolVerificationKey_ed25519", "5820" + "44" * 32),
    "hot": ("ConstitutionalCommitteeHotVerificationKey_ed25519", "5820" + "45" * 32),
}
CREATE = [
    f"action create-info {BASE}",
    f"action create-info {ANCHOR} --deposit 0 --return-addr {MAIN}",
    f"action create-no-confidence {BASE}",
    f"action create-no-confidence {BASE} {PREV}",
    f"action create-constitution {BASE} --constitution-url http://c --constitution-hash {HASH}",
    f"action create-constitution {BASE} {PREV} --constitution-url http://c --constitution-hash "
    f"{HASH} --constitution-script-hash {KEY}",
    f"action create-hardfork {BASE} --protocol-major-version 12 --protocol-minor-version 0",
    f"action create-hardfork {BASE} {PREV} --protocol-major-version 11 --protocol-minor-version 1",
    f"action update-committee {BASE} --threshold 2/3",
    f"action update-committee {BASE} {PREV} --threshold 1/2 --remove-cc-cold-verification-key-hash "
    f"{'6b' * 28} --remove-cc-cold-verification-key-hash {KEY} "
    f"--add-cc-cold-verification-key-hash {'7c' * 28},9 --add-cc-cold-verification-key-hash {KEY},8",
    f"action create-treasury-withdrawal {BASE} --funds-receiving-stake-verification-key-file stake "
    "--transfer 5",
    f"action create-treasury-withdrawal {ANCHOR} --deposit 1 --return-addr {MAIN} "
    "--funds-receiving-stake-verification-key-file stake --transfer 0",
    f"action create-protocol-parameters-update {BASE} --protocol-parameters-update changes",
] + [
    f"vote create --vote {vote} {VOTE} {voter}{anchor}"
    for vote, voter, anchor in [
        ("yes", "--drep-verification-key-file drep", ""),
        ("no", "--drep-verification-key-file drep", f" {ANCHOR}"),
        ("abstain", "--cold-verification-key-file pool", ""),
        ("yes", "--cc-hot-verification-key-file hot", f" {ANCHOR}"),
    ]
]


def theirs(args):
    """The command line with cardano-cli's names."""
    line, args = [], list(args)
    is_mainnet = MAIN in args
    if args[0] == "action":
        line = args[:2] + ["--mainnet" if is_mainnet else "--testnet"]
        args = args[2:]
    names = {"--deposit": "--governance-action-deposit", "--return-addr": "--deposit-return-stake-address"}
    while args:
        arg = args.pop(0)
        if arg == "--vote":
            line.append("--" + args.pop(0))
        elif arg == "--protocol-parameters-update":
            # `changes`
            line += ["--min-fee-linear", "44"]
            args.pop(0)
        elif arg == "--add-cc-cold-verification-key-hash":
            key, epoch = args.pop(0).split(",")
            line += [arg, key, "--epoch", epoch]
        else:
            line.append(names.get(arg, arg))
    return line


def run(folder, era, *args):
    line = [CLI, era, "governance", *args]
    done = subprocess.run(line, cwd=folder, capture_output=True, text=True)
    return done.stdout if done.returncode == 0 else None


def update(text):
    fixture = HERE.parent / "param_update" / text
    return [(case["options"], case["cborHex"]) for case in json.loads(fixture.read_text())["cases"]]


def envelope(cbor, kind="Governance proposal", description=""):
    return {"type": kind, "description": description, "cborHex": cbor}


def head(major, number):
    return bytes([major << 5 | number]) if number < 24 else bytes([major << 5 | 24, number])


def text(string):
    string = string.encode()
    return head(3, len(string)) + string


def proposal(action, url="http://a", address="e0" + KEY, deposit=b"\x07"):
    anchor = b"\x82" + text(url) + bytes.fromhex("5820" + HASH)
    return (b"\x84" + deposit + bytes.fromhex("581d" + address) + bytes.fromhex(action) + anchor).hex()


def key(byte, kind="00"):
    return f"82{kind}581c" + byte * 28


ACTION = "825820" + "cd" * 32 + "03"
PROCEDURE = "8201f6"
MANY = 30
URLS = ["", "a: b", "- x", "it's \"q\" \\ /", "a\tb\nc", "\u001b[31m\u007f\u0085\u200b", "\u00e9\u4e2d\U0001f600", "null", "12", "<&>", " a "]
ACTIONS = {
    "info": proposal("8106"),
    "script-return": proposal("8106", address="f1" + KEY),
    "big-deposit": proposal("8106", deposit=b"\x1b" + b"\xff" * 8),
    "withdrawals": proposal(f"8302a3581de0{KEY}05581df0{'11' * 28}06581de1{'22' * 28}00581c{'33' * 28}"),
    "no-withdrawals": proposal("8302a0f6"),
    "committee": proposal(
        f"8504{ACTION}d9010282{key('66', '01')}{key('55')}a2{key('88')}182a{key('77', '01')}07d81e820203"
    ),
    "committee-one": proposal("8504f6d9010280a0d81e820101"),
    "committee-untagged": proposal(f"8504f681{key('66')}a0d81e820102"),
    "constitution-script": proposal(f"8305{ACTION}8282{text('http://c').hex()}5820{HASH}581c{KEY}"),
    "dijkstra-parameters": proposal(f"8400f6a2181f0718221903e8581c{KEY}"),
    "indefinite-committee": proposal("9f04f6d9010280a0d81e820102ff"),
    "indefinite-open": proposal("9f0606ff"),
    "bad-action": proposal("8107"),
    "bad-address": proposal("8106", address="e2" + KEY),
    "trailing": proposal("8106") + "00",
    "short": proposal("8106")[:-2],
    "indefinite": proposal("9f06ff"),
} | {f"url-{i}": proposal("8106", url=url) for i, url in enumerate(URLS)}
many = "".join(key(f"{i:02x}") for i in range(MANY))
many_added = "".join(key(f"{i:02x}", "01") + "05" for i in range(MANY))
ACTIONS["committee-many"] = proposal(f"8504f6d901029f{many}ffbf{many_added}ffd81e820102")
voters = [f"82{kind:02x}581c{'5a' * 28}" for kind in range(5)]
VOTES = {
    "every-voter": f"a5{''.join(f'{voter}a1{ACTION}{PROCEDURE}' for voter in voters)}",
    "other-order": f"a5{''.join(f'{voter}a1{ACTION}{PROCEDURE}' for voter in voters[::-1])}",
    "every-vote": "a1" + voters[2] + "a3"
    + "".join(f"825820{'cd' * 32}{i:02x}82{vote:02x}f6" for i, vote in [(12, 0), (2, 1), (1, 2)]),
    "anchor": f"a1{voters[4]}a1{ACTION}820082{text(URLS[3]).hex()}5820{HASH}",
    "none": "a0",
    "no-actions": f"a1{voters[0]}a0",
    "bad-voter": f"a18205581c{KEY}a1{ACTION}{PROCEDURE}",
    "bad-vote": f"a1{voters[0]}a1{ACTION}8203f6",
    "trailing": f"a1{voters[0]}a1{ACTION}{PROCEDURE}00",
    "many": "a1" + voters[2] + "bf"
    + "".join(f"825820{'cd' * 32}{head(0, i).hex()}{PROCEDURE}" for i in range(MANY)) + "ff",
}


def main():
    version = subprocess.run([CLI, "--version"], capture_output=True, text=True).stdout
    result = {"cardano_cli": version.replace("\n", " ").strip(), "files": {}, "create": [], "view": []}
    with tempfile.TemporaryDirectory() as folder:
        folder = pathlib.Path(folder)
        for name, (kind, cbor) in FILES.items():
            result["files"][name] = json.dumps(envelope(cbor, kind))
            (folder / name).write_text(result["files"][name])
        result["files"]["changes"] = '{"txFeePerByte": 44}'
        views = []
        for line in CREATE:
            for era in ("conway", "dijkstra"):
                out = folder / "out"
                out.unlink(missing_ok=True)
                assert run(folder, era, *theirs(line.split()), "--out-file", "out") == "", line
                file = out.read_text()
                result["create"].append({"era": era, "args": line, "file": file})
            views.append((line.split()[0], line, json.loads(file)))
        updates = update("cardano-cli-11.7.json")
        views += [("action", options, envelope(cbor)) for options, cbor in updates]
        views += [("action", name, envelope(cbor)) for name, cbor in ACTIONS.items()]
        kind = "Governance voting procedures"
        views += [("vote", name, envelope(cbor, kind)) for name, cbor in VOTES.items()]
        info, vote = ACTIONS["info"], VOTES["every-voter"]
        for name, what, file in [
            ("other type", "action", envelope(info, "GovernanceActionConway")),
            ("description", "action", envelope(info, description="x")),
            ("no description", "action", {"type": "Governance proposal", "cborHex": info}),
            ("other type", "vote", envelope(vote, "VoteConway")),
            ("no description", "vote", {"type": kind, "cborHex": vote}),
        ]:
            views.append((what, name, file))
        for what, name, file in views:
            (folder / "file").write_text(json.dumps(file))
            for era in ("conway", "dijkstra"):
                case = {"era": era, "view": what, "name": name, "file": file}
                for form in ("json", "yaml"):
                    case[form] = run(
                        folder, era, what, "view", f"--{what}-file", "file", f"--output-{form}"
                    )
                assert run(folder, era, what, "view", f"--{what}-file", "file") == case["json"]
                other = result["view"][-1] if result["view"] else {}
                if era == "dijkstra" and all(case[form] == other[form] for form in ("json", "yaml")):
                    other["era"] = "both"
                else:
                    result["view"].append(case)
    print(json.dumps(result, indent=1))


main()
