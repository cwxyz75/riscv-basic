#!/usr/bin/env python3
"""SGN6 item 7 (OD476): if the process server dies, `init` ends the sessions and the services and starts them again.

Boots the `repl` kernel and types `pidd-restart` at init's test prompt: initdemo then runs init's own supervision (`daemons/src/init_stack.rs`)
and kills `pidd` once twelve processes run, which the script brings about with a pipeline. Expectations are derived from OD476, not from a run:

  * the first session works, and its programs have PIDs;
  * when `pidd` dies the session and everything in it ends, and `init` says that it starts again;
  * the new session works as the first did: its table is new (the shell has the PID the first one had), a program can be started, waited for and
    listed, and its `ps` lists the shell and itself alone;
  * `halt` still powers the machine off, and the kernel finds nothing left over.

A disk is attached, and each session mounts its volume: the second one's `devmgr`, `volmgr` and `fsd` claim what the first one's held.

Usage: sgn6_pidd_restart_test.py REPL_ELF [--break-expectation]
"""
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import s4a_serial_test as base  # noqa: E402
import s4e_shell_test as shell  # noqa: E402  (the volume it makes)


def fail(session, msg):
    print(f"sgn6 pidd restart test FAILED: {msg}")
    print(f"last lines: {[l[:90] for l in session.seen[-12:]]}")
    print(f"partial line: {session.partial!r}")
    session.p.kill()
    sys.exit(1)


base.fail = fail


class Session(base.Session):
    """As the shell test's: the unterminated prompt is kept visible, so that typing waits for it."""

    def __init__(self, kernel):
        self.partial = b""
        super().__init__(kernel)

    def _pump(self):
        buf = b""
        while True:
            c = self.p.stdout.read(1)
            if not c:
                break
            if c == b"\r":
                continue
            if c == b"\n":
                self.lines.put(buf)
                buf = b""
            else:
                buf += c
            self.partial = buf
        self.lines.put(None)

    def prompt(self):
        deadline = time.time() + base.TIMEOUT
        while self.partial != b"$ ":
            if time.time() > deadline:
                fail(self, "timed out waiting for the prompt")
            time.sleep(0.01)

    def type(self, text):
        self.prompt()
        self.partial = b""
        self.p.stdin.write(text + b"\n")
        self.p.stdin.flush()

    def find(self, pattern, what):
        """The first line from here on that matches: services print their own lines between."""
        while True:
            m = re.search(pattern, self.next_line(what))
            if m:
                return m


def mounted(s, what):
    """The volume is mounted a moment after the prompt: until `ls /mnt/store` says nothing."""
    deadline = time.time() + base.TIMEOUT
    while time.time() < deadline:
        s.type(b"ls /mnt/store")
        s.find(rb"^\$ ls /mnt/store$", f"{what}: the echo")
        s.type(b"echo listed")
        said = []
        while (line := s.next_line(f"{what}: the volume")) != b"listed":
            said.append(line)
        if not any(b"not found" in line for line in said):
            return
        time.sleep(1)
    fail(s, f"{what}: the volume never came up")


def use(s, what, broken):
    """What a working session does: the shell's PID, and a program listed beside it."""
    s.type(b"ps")
    s.find(rb"PID STATE COMMAND", f"{what}: ps")
    rows = [s.next_line(f"{what}: a row of ps") for _ in range(2)]
    matched = [re.fullmatch(rb"(\d+) R " + name, row) for name, row in zip([b"sh", b"ps"], rows)]
    if not all(matched):
        fail(s, f"{what}: ps does not list the shell and itself: {rows}")
    sh, ps = (int(m.group(1)) for m in matched)
    if ps <= sh:
        fail(s, f"{what}: ps has PID {ps}, not above the shell's {sh}")
    s.type(b"busybox echo " + what.encode() + b" | busybox cat")
    # (the echo of the command comes at once: `ps` had no third row)
    if (line := s.next_line(f"{what}: the next command")) != b"$ busybox echo " + what.encode() + b" | busybox cat":
        fail(s, f"{what}: after the rows of ps came {line!r}")
    s.find(rb"^" + (b"nothing" if broken else what.encode()) + rb"$", f"{what}: a pipeline")
    return sh


def main():
    broken = "--break-expectation" in sys.argv
    _, img = shell.make_volume()
    Session.EXTRA_ARGS = ["-drive", f"file={img},if=none,format=raw,id=pd0",
                          "-device", "virtio-blk-pci,iommu_platform=on,disable-legacy=on,addr=0x5,drive=pd0,num-queues=1"]
    Session.RAM = "512M"
    s = Session(sys.argv[1])
    s.skip_to(base.BANNER, "the banner")
    s.p.stdin.write(b"pidd-restart\n")
    s.p.stdin.flush()
    first = use(s, "before", False)
    mounted(s, "before")
    s.type(b" | ".join([b"busybox sleep 100000"] + [b"busybox cat"] * 11))
    s.find(rb"init: pidd ended: the sessions and the services start again", "init's restart")
    second = use(s, "after", broken)
    mounted(s, "after")
    if second != first:
        fail(s, f"the new session's shell has PID {second} and the old one's had {first}: the table is not new")
    s.type(b"halt")
    s.find(rb"##TEST interactive_init_exits_cleanly PASS", "a clean exit")
    s.find(rb"##TEST interactive_nothing_survives_init PASS", "nothing left over")
    s.p.kill()
    os.unlink(img)
    print("sgn6 pidd restart test passed")


if __name__ == "__main__":
    main()
