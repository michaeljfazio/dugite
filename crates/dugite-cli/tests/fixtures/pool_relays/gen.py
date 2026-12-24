#!/usr/bin/env python3
"""What cardano-cli makes of the relay options of `stake-pool registration-certificate`.

    python3 gen.py <cardano-cli> > cardano-cli-11.7.txt

Runs cardano-cli with every sequence of up to four relay options. A sequence has one letter for
each option, and the option at place N (from 1) has a value with N in it: see OPTIONS. A line has
a sequence that cardano-cli takes and the relays in its certificate, as CBOR in hex. It refuses
all sequences that have no line.
"""

import itertools
import json
import pathlib
import subprocess
import sys
import tempfile

OPTIONS = {
    "4": ("--pool-relay-ipv4", "1.2.3.%d"),
    "6": ("--pool-relay-ipv6", "2001:db8::%d"),
    "p": ("--pool-relay-port", "%d"),
    "s": ("--single-host-pool-relay", "s%d"),
    "m": ("--multi-host-pool-relay", "m%d"),
}
KEYS = {
    "cold": "StakePoolVerificationKey_ed25519",
    "vrf": "VrfVerificationKey_PraosVRF",
    "stake": "StakeVerificationKeyShelley_ed25519",
}


def end_of(data, at):
    """The end of the CBOR item at `at`. All lengths are definite here."""
    major, count = data[at] >> 5, data[at] & 31
    at += 1
    if 24 <= count < 28:
        size = 1 << (count - 24)
        count = int.from_bytes(data[at : at + size], "big")
        at += size
    if major in (2, 3):
        return at + count
    for _ in range({4: count, 5: 2 * count, 6: 1}.get(major, 0)):
        at = end_of(data, at)
    return at


def relays(cardano_cli, folder, sequence):
    args = [cardano_cli, "conway", "stake-pool", "registration-certificate"]
    args += ["--cold-verification-key-file", "cold", "--vrf-verification-key-file", "vrf"]
    args += ["--pool-pledge", "0", "--pool-cost", "0", "--pool-margin", "0"]
    args += ["--pool-reward-account-verification-key-file", "stake"]
    args += ["--pool-owner-stake-verification-key-file", "stake", "--mainnet"]
    for place, letter in enumerate(sequence, 1):
        option, value = OPTIONS[letter]
        args += [option, value % place]
    out = folder / "out"
    out.unlink(missing_ok=True)
    done = subprocess.run(args + ["--out-file", "out"], cwd=folder, capture_output=True)
    if done.returncode != 0:
        return None
    certificate = bytes.fromhex(json.loads(out.read_text())["cborHex"])
    at = 1  # behind the head of a list of ten; the relays are the ninth
    for _ in range(8):
        at = end_of(certificate, at)
    return certificate[at : end_of(certificate, at)].hex()


def main():
    cardano_cli = pathlib.Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory() as name:
        folder = pathlib.Path(name)
        for name, kind in KEYS.items():
            envelope = {"type": kind, "description": "", "cborHex": "5820" + "11" * 32}
            (folder / name).write_text(json.dumps(envelope))
        for length in range(1, 5):
            for letters in itertools.product(OPTIONS, repeat=length):
                sequence = "".join(letters)
                taken = relays(cardano_cli, folder, sequence)
                if taken is not None:
                    print(sequence, taken)


main()
