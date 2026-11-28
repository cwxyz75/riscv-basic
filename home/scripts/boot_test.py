#!/usr/bin/env python3
"""Boot the kernel in QEMU non-interactively and check the serial output.

Command line:
    boot_test.py KERNEL_ELF --expect "text" [--expect "more"] [--stdin FILE] [--timeout 10]

Exit status 0 if every --expect string appears in the output, 1 otherwise.
QEMU is killed after --timeout seconds if it has not exited on its own (the
kernel shuts down via SBI when it has nothing left to do, but an interactive
BASIC session never will, so a timeout is a normal way for a test to end).

As a module (see console_test.py), `boot()` runs QEMU with bytes on the serial
port and `check()` reports missing strings. Output is compared with CRLF
normalised to LF.
"""
import argparse
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time


def monitor_socket():
    """A fresh path for a QEMU monitor on a unix socket, and the `-monitor` argument that listens there.

    A unix socket in a directory of its own cannot be taken by anyone else between choosing the name and
    QEMU listening on it (a loopback TCP port chosen by binding port 0 and closing it can be, and was: the
    smoke of run 46162173974 failed with `Address already in use`). The path is kept short, as `sun_path`
    holds about a hundred bytes and `$TMPDIR` can be long."""
    base = tempfile.gettempdir()
    if len(base) > 60 and os.path.isdir("/tmp"):
        base = "/tmp"
    path = os.path.join(tempfile.mkdtemp(prefix="qmon-", dir=base), "m")
    return f"unix:{path},server,nowait", path


def monitor_command(path: str, command: str, settle: float = 1.0) -> None:
    """Send one command to the QEMU monitor listening on the unix socket `path` (see `monitor_socket`)."""
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as m:
        m.settimeout(5)
        m.connect(path)
        buffer = b""
        while b"(qemu)" not in buffer:
            chunk = m.recv(4096)
            if not chunk:
                raise ConnectionError("the QEMU monitor closed before its prompt")
            buffer += chunk
        m.sendall(command.encode() + b"\n")
        time.sleep(settle)  # screendump writes the file before returning


def boot(
    kernel: str,
    stdin_data=b"",
    timeout: float = 10.0,
    qemu: str = "qemu-system-riscv64",
    wait_for: str = "",
    stop_when=(),
    menu_choice: bytes = b"1",
    extra_args=(),
    monitor: str = "none",
):
    """Boot `kernel`, send `stdin_data` to the serial port, return (text, timed_out, returncode).

    `stdin_data` is either bytes, or a list of (bytes, pause_seconds) steps sent
    one after another with a pause after each (to let time pass between inputs).
    A step whose first element is a string or a predicate (taking the output so
    far) does not send anything: it waits until that string appears or the
    predicate holds.

    The kernel starts with a language menu ("2) LOGO" is its last option line).
    `extra_args` are added to the QEMU command line (for example
    `["-device", "ramfb"]`) and `monitor` is the QEMU `-monitor` argument
    (default none; the framebuffer tests use a unix-socket monitor from
    `monitor_socket()`).

    Once the menu is shown, `menu_choice` (default `1`, BASIC) is sent as the first
    keypress; pass `b""` to drive the menu yourself.

    If `wait_for` is given, the input is sent only once that text has appeared in
    the output (so it is not typed into a machine that is still booting, where
    the firmware may swallow it); otherwise it is sent immediately.

    If `stop_when` is given (strings, or predicates taking the output so far),
    QEMU is killed as soon as every one holds (for an interactive kernel that
    never exits on its own); this is not reported as a timeout.
    """
    cmd = [
        qemu,
        "-machine", "virt",
        "-bios", "default",
        "-display", "none",
        "-serial", "stdio",
        "-monitor", monitor,
        *extra_args,
        "-kernel", kernel,
    ]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    captured = bytearray()

    def reader():
        while True:
            chunk = proc.stdout.read1(4096)
            if not chunk:
                return
            captured.extend(chunk)

    thread = threading.Thread(target=reader, daemon=True)
    thread.start()

    deadline = time.monotonic() + timeout

    def seen_text() -> str:
        return bytes(captured).decode("utf-8", errors="replace").replace("\r\n", "\n")

    if menu_choice:
        while "2) LOGO" not in seen_text() and proc.poll() is None and time.monotonic() < deadline:
            time.sleep(0.02)
        if proc.poll() is None:
            proc.stdin.write(menu_choice)
            proc.stdin.flush()
    marker = wait_for.encode()
    while marker and marker not in captured and proc.poll() is None and time.monotonic() < deadline:
        time.sleep(0.02)
    steps = [(stdin_data, 0.0)] if isinstance(stdin_data, (bytes, bytearray)) else list(stdin_data)
    for chunk, pause in steps:
        if proc.poll() is not None:
            break
        if isinstance(chunk, str) or callable(chunk):
            holds = chunk if callable(chunk) else (lambda t, s=chunk: s in t)
            while not holds(seen_text()) and proc.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            continue
        try:
            proc.stdin.write(chunk)
            proc.stdin.flush()
        except BrokenPipeError:
            break
        end = time.monotonic() + pause
        while time.monotonic() < end and proc.poll() is None:
            time.sleep(0.02)
    timed_out = False
    while proc.poll() is None:
        if stop_when:
            seen = bytes(captured).decode("utf-8", errors="replace").replace("\r\n", "\n")
            if all(w(seen) if callable(w) else w in seen for w in stop_when):
                proc.kill()
                break
        if time.monotonic() >= deadline:
            timed_out = True
            proc.kill()
            break
        time.sleep(0.02)
    proc.wait()
    thread.join(timeout=2)
    if monitor.startswith("unix:"):
        # (the private directory `monitor_socket` made for this boot's monitor goes with it)
        directory = os.path.dirname(monitor[len("unix:"):].split(",")[0])
        if os.path.basename(directory).startswith("qmon-"):
            shutil.rmtree(directory, ignore_errors=True)
    text = bytes(captured).decode("utf-8", errors="replace").replace("\r\n", "\n")
    return text, timed_out, proc.returncode


def check(text: str, expects: list, timed_out: bool, returncode, forbidden=()) -> int:
    """Print a verdict; return 0 if every expected string is in `text` and no
    forbidden string is, else 1."""
    missing = [e for e in expects if e not in text]
    present = [f for f in forbidden if f in text]
    if missing or present:
        print("boot test FAILED; missing:", missing, "| unexpectedly present:", present, file=sys.stderr)
        print("timed out:", timed_out, "| exit status:", returncode, file=sys.stderr)
        print("--- captured output ---", file=sys.stderr)
        print(text, file=sys.stderr)
        return 1
    print("boot test passed" + (" (QEMU killed at timeout)" if timed_out else ""))
    return 0


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("kernel")
    ap.add_argument("--expect", action="append", default=[], help="substring that must appear")
    ap.add_argument("--stdin", help="file whose contents are sent to the serial port")
    ap.add_argument("--timeout", type=float, default=10.0)
    ap.add_argument("--qemu", default="qemu-system-riscv64")
    args = ap.parse_args()

    stdin_data = b""
    if args.stdin:
        with open(args.stdin, "rb") as f:
            stdin_data = f.read()

    text, timed_out, returncode = boot(args.kernel, stdin_data, args.timeout, args.qemu)
    return check(text, args.expect, timed_out, returncode)


if __name__ == "__main__":
    sys.exit(main())
