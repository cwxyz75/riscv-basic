"""QEMU's listeners without a loopback-port race: unix sockets for the monitor and the stream netdevs, and host forwards that pick
their own port and are read back from the monitor.

Choosing a loopback port by binding port 0, closing the socket and handing the number to QEMU is a time-of-check-to-time-of-use
race: another socket (a parallel boot's QEMU, an outgoing connection's ephemeral port) can take the number in the gap, and QEMU
then fails with `Address already in use` (the home smoke of run 46162173974). Here a listener QEMU makes for the harness is a unix
socket in a fresh directory of its own (`socket_path`), which nobody else can name; and a host forward (`hostfwd=...:0-:PORT`) is
bound by slirp itself on a port the kernel picks, which `hostfwd_ports` reads from the monitor's `info usernet`.
"""
import os
import re
import socket
import tempfile
import time


def socket_path(name: str) -> str:
    """A fresh path for a unix socket, in a new directory only this user can enter. Short, as `sun_path` holds about a hundred
    bytes and `$TMPDIR` can be long."""
    base = tempfile.gettempdir()
    if len(base) > 60 and os.path.isdir("/tmp"):
        base = "/tmp"
    return os.path.join(tempfile.mkdtemp(prefix="qsock-", dir=base), name)


def monitor_args(path: str) -> list:
    """The `-monitor` arguments for a human monitor listening on the unix socket `path`."""
    return ["-monitor", f"unix:{path},server,nowait"]


def connect_unix(path: str, wait: float = 10.0) -> socket.socket:
    """Connect to the unix socket `path`, waiting up to `wait` seconds for its listener to appear."""
    end = time.monotonic() + wait
    while True:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.connect(path)
            return s
        except (FileNotFoundError, ConnectionRefusedError):
            s.close()
            if time.monotonic() > end:
                raise
            time.sleep(0.05)


def monitor_command(path: str, command: str, wait: float = 10.0) -> str:
    """Run one human-monitor command on the monitor at `path` and return its output."""
    with connect_unix(path, wait) as m:
        m.settimeout(10)
        buffer = b""
        while b"(qemu)" not in buffer:
            chunk = m.recv(4096)
            if not chunk:
                raise ConnectionError("the QEMU monitor closed before its prompt")
            buffer += chunk
        m.sendall(command.encode() + b"\n")
        out = b""
        # the monitor echoes the command, prints the output and a new prompt
        while out.count(b"(qemu)") < 1:
            chunk = m.recv(4096)
            if not chunk:
                break
            out += chunk
    text = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", out.decode(errors="replace"))
    return text.split("(qemu)")[0]


HOSTFWD = re.compile(r"^\s*(TCP|UDP)\[HOST_FORWARD\]\s+\d+\s+\S+\s+(\d+)\s+\S+\s+(\d+)", re.M)


def hostfwd_ports(path: str) -> dict:
    """{(protocol, guest port): host port} of the host forwards of the slirp network on the QEMU whose monitor is at `path`,
    protocol "tcp" or "udp", as slirp bound them (`info usernet`)."""
    return {(m[1].lower(), int(m[3])): int(m[2]) for m in HOSTFWD.finditer(monitor_command(path, "info usernet"))}
