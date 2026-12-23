#!/usr/bin/env python3
"""Make every TCP connection between two nodes a simultaneous open. macOS, no root.

A node that listens on 0.0.0.0:P and dials from port P is given a neighbour here: a
second listener on 127.0.0.1:P, whose accept queue is full. The kernel hands a SYN to
the most specific listener, and a full one drops it without a reset. So a node that
dials 127.0.0.1:P stays in SYN_SENT, and its SYN never reaches the other node's
listener. With both ports held, the one thing left that can answer a SYN between the
two ports is the other node's own SYN_SENT socket: a simultaneous open.

Prints one line per event until SIGTERM, then what the accept queues held:

  HOLDING <port> <port>              both queues are full, start the nodes now
  PAIR <local> <remote> <state>      a socket between the two ports changed state
  LEAK <port>                        a probe connected: the port is not held
  RESULT leaks=<n> foreign=<n>       foreign: queued connections that are not ours

Only leaks=0 foreign=0 proves that a connection between the ports was a simultaneous
open. Exit 0 then, else 1. Exit 2 when the ports cannot be held.
"""

import argparse
import select
import signal
import socket
import subprocess
import sys
import time

HOST = "127.0.0.1"


def reusable() -> socket.socket:
    sock = socket.socket()
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
    return sock


def dial(sock: socket.socket, port: int) -> None:
    sock.setblocking(False)
    sock.connect_ex((HOST, port))


def connected(sock: socket.socket, wait: float) -> bool:
    if not select.select([], [sock], [], wait)[1]:
        return False
    return sock.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR) == 0


class Held:
    """A listener on 127.0.0.1:port with a full accept queue."""

    def __init__(self, port: int) -> None:
        self.port = port
        self.listener = reusable()
        self.listener.bind((HOST, port))
        self.listener.listen(1)
        self.fillers: list[socket.socket] = []
        for _ in range(300):
            if not self.probe(0.3):
                return
        raise OSError(f"the accept queue of port {port} does not fill")

    def probe(self, wait: float) -> bool:
        """Whether a new connection to the port succeeds. It then fills the queue."""
        sock = socket.socket()
        dial(sock, self.port)
        if connected(sock, wait):
            self.fillers.append(sock)
            return True
        sock.close()
        return False

    def foreign(self) -> int:
        """Empty the queue; how many of its connections are not ours."""
        ours = {sock.getsockname() for sock in self.fillers}
        self.listener.setblocking(False)
        count = 0
        while True:
            try:
                sock, peer = self.listener.accept()
            except BlockingIOError:
                return count
            except ConnectionAbortedError:
                continue
            count += peer not in ours
            sock.close()


def pair_states(netstat: str, ports: tuple[int, int]) -> dict[tuple[int, int], str]:
    """The sockets between the two ports in the output of `netstat -an -p tcp`."""
    states = {}
    for line in netstat.splitlines():
        fields = line.split()
        if len(fields) != 6 or not fields[0].startswith("tcp"):
            continue
        ends = [field.rpartition(".") for field in fields[3:5]]
        if any(host != HOST or not port.isdigit() for host, _, port in ends):
            continue
        local, remote = (int(port) for _, _, port in ends)
        if (local, remote) in (ports, ports[::-1]):
            states[(local, remote)] = fields[5]
    return states


def netstat() -> str:
    return subprocess.run(["netstat", "-an", "-p", "tcp"], capture_output=True, text=True).stdout


def say(text: str) -> None:
    print(time.strftime("%H:%M:%SZ", time.gmtime()), text, flush=True)


def hold(ports: tuple[int, int]) -> int:
    ends: list[int] = []
    for name in (signal.SIGTERM, signal.SIGINT):
        signal.signal(name, lambda number, _frame: ends.append(number))
    try:
        held = [Held(port) for port in ports]
    except OSError as error:
        say(f"cannot hold the ports: {error}")
        return 2
    say(f"HOLDING {ports[0]} {ports[1]}")
    leaks, seen, next_probe = 0, {}, 0.0
    while not ends:
        if time.monotonic() >= next_probe:
            next_probe = time.monotonic() + 1
            for port in held:
                if port.probe(0.05):
                    leaks += 1
                    say(f"LEAK {port.port}")
        states = pair_states(netstat(), ports)
        for pair in sorted(set(states) | set(seen)):
            if states.get(pair) != seen.get(pair):
                say(f"PAIR {pair[0]} {pair[1]} {states.get(pair, 'gone')}")
        seen = states
        time.sleep(0.1)
    # A slow probe above may have been a connection that was about to succeed.
    leaks += sum(port.probe(1) for port in held)
    foreign = sum(port.foreign() for port in held)
    say(f"RESULT leaks={leaks} foreign={foreign}")
    return 0 if leaks == foreign == 0 else 1


def free_ports() -> tuple[int, int]:
    socks = [socket.socket(), socket.socket()]
    for sock in socks:
        sock.bind((HOST, 0))
    first, second = (sock.getsockname()[1] for sock in socks)
    for sock in socks:
        sock.close()
    return first, second


def self_test() -> int:
    """Two sockets that behave as the nodes do, held and then not held."""
    text = (
        "tcp4       0      0  127.0.0.1.3111   127.0.0.1.3112   SYN_SENT\n"
        "tcp4       0      0  127.0.0.1.3112   127.0.0.1.3111   ESTABLISHED\n"
        "tcp4       0      0  127.0.0.1.3111   127.0.0.1.31120  ESTABLISHED\n"
        "tcp4       0      0  *.3111           *.*              LISTEN\n"
    )
    assert pair_states(text, (3111, 3112)) == {
        (3111, 3112): "SYN_SENT",
        (3112, 3111): "ESTABLISHED",
    }

    ports = free_ports()

    def node_socket(port: int) -> socket.socket:
        sock = reusable()
        sock.bind(("0.0.0.0", port))
        return sock

    def node_listeners() -> list[socket.socket]:
        socks = [node_socket(port) for port in ports]
        for sock in socks:
            sock.listen(8)
        return socks

    held = [Held(port) for port in ports]
    listeners = node_listeners()
    first = node_socket(ports[0])
    dial(first, ports[1])
    assert not connected(first, 2), "a held port answered"
    assert pair_states(netstat(), ports) == {ports: "SYN_SENT"}
    second = node_socket(ports[1])
    dial(second, ports[0])
    assert connected(first, 2) and connected(second, 2), "the two dials did not cross"
    for sender, receiver in ((first, second), (second, first)):
        sender.send(b"x")
        assert select.select([receiver], [], [], 2)[0] and receiver.recv(1) == b"x"
    assert not select.select(listeners, [], [], 0.2)[0], "a node's listener saw it"
    assert [port.foreign() for port in held] == [0, 0]
    for sock in (first, second, *listeners):
        sock.close()

    # A queue that took in someone else's connection says so.
    port = Held(free_ports()[0])
    port.listener.setblocking(False)
    port.listener.accept()[0].close()
    stranger = socket.socket()
    dial(stranger, port.port)
    assert connected(stranger, 2)
    assert port.foreign() == 1
    print("ALL PASS")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("ports", type=int, nargs="*", metavar="PORT")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if sys.platform != "darwin":
        print("this has only been tried on macOS", file=sys.stderr)
        return 2
    if args.self_test:
        return self_test()
    if len(args.ports) != 2:
        parser.error("two ports, please")
    return hold((args.ports[0], args.ports[1]))


if __name__ == "__main__":
    sys.exit(main())
