#!/usr/bin/env python3
"""Send the bytes of a transaction to a node as they are, over LocalTxSubmission.

cardano-cli and dugite-cli both read a transaction file with their own decoder first, so neither can
ask a node about bytes that the decoder refuses. This client knows nothing of transactions.

Usage: submit-raw.py --socket PATH --magic N --era INDEX --in FILE
  INDEX  the era's place among Cardano's eras: Byron 0 ... Conway 6, Dijkstra 7
  FILE   a text envelope; only its cborHex is used

Prints one line. Exit code 0: accepted. 1: refused, by a rejection with its reason in hex, or by
closing the connection, which is what a node does with bytes it cannot decode. 2: nothing measured.
"""
import argparse
import json
import socket
import struct
import sys

N2C_VERSIONS = range(16, 25)


def head(major, n):
    for width, code in ((1, 24), (2, 25), (4, 26), (8, 27)):
        if n < 24:
            return bytes([major << 5 | n])
        if n < 1 << 8 * width:
            return bytes([major << 5 | code]) + n.to_bytes(width, "big")
    raise ValueError(n)


def proposal(magic):
    body = b"".join(
        head(0, 0x8000 | v) + b"\x82" + head(0, magic) + b"\xf4" for v in N2C_VERSIONS
    )
    return b"\x82\x00" + head(5, len(N2C_VERSIONS)) + body


def send(sock, protocol, payload):
    for i in range(0, len(payload), 12288):
        part = payload[i : i + 12288]
        sock.sendall(struct.pack(">IHH", 0, protocol, len(part)) + part)


def read_exact(sock, n):
    data = b""
    while len(data) < n:
        part = sock.recv(n - len(data))
        if not part:
            raise ConnectionResetError
        data += part
    return data


def receive(sock):
    _, _, size = struct.unpack(">IHH", read_exact(sock, 8))
    return read_exact(sock, size)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--socket", required=True)
    ap.add_argument("--magic", type=int, required=True)
    ap.add_argument("--era", type=int, required=True)
    ap.add_argument("--in", dest="file", required=True)
    args = ap.parse_args()
    try:
        with open(args.file) as f:
            tx = bytes.fromhex(json.load(f)["cborHex"])
        sock = socket.socket(socket.AF_UNIX)
        sock.settimeout(20)
        sock.connect(args.socket)
        send(sock, 0, proposal(args.magic))
        answer = receive(sock)
        if answer[:2] != b"\x83\x01":
            print("not measured: no handshake:", answer.hex()[:80])
            return 2
    except (OSError, ValueError, KeyError) as e:
        print("not measured:", repr(e))
        return 2
    try:
        # MsgSubmitTx [0, [era, tag 24 (bytes)]]
        send(sock, 6, b"\x82\x00\x82" + head(0, args.era) + b"\xd8\x18" + head(2, len(tx)) + tx)
        answer = receive(sock)
    except socket.timeout:
        print("not measured: no answer in 20 s")
        return 2
    except OSError:
        print("refused: the node closed the connection")
        return 1
    if answer[:2] == b"\x81\x01":
        print("accepted")
        return 0
    if answer[:2] == b"\x82\x02":
        print("refused:", answer.hex()[:400])
        return 1
    print("not measured: unknown answer", answer.hex()[:80])
    return 2


if __name__ == "__main__":
    sys.exit(main())
