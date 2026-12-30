#!/usr/bin/env python3
"""UV5 acceptance check: sessions built from profiles, in QEMU.

Boots the `repl` kernel, types `sessions` at init's test prompt; init then runs a script in a session of each profile
(`alice`, `bob`), each on a terminal socket it holds (so the shell is in its non-interactive mode: no prompt, no echo), and
prints what came back, one line per line, prefixed with the profile. EXACT expectations, derived by hand from
USER-VIEW-SPEC section 10 and the profiles in `bootfs/etc/profiles/`:

- a session knows its identity (`USER`, `UID`, `HOME`, and the profile's own `EDITOR`) and starts in `/home`, which is the
  profile's own directory of the image (`homes/<name>`);
- another profile's home is not there: not by `/homes/...`, not by `/home`, and the profiles themselves are not readable;
- the root a session sees has no `homes` and no profiles;
- closing a session ends its job: a program that never ends is gone, and the session's job holds no processes.

Usage: uv5_sessions_test.py REPL_KERNEL_ELF [--break-expectation]
"""
import re
import sys

sys.path.insert(0, __import__("os").path.dirname(__file__))
import s4a_serial_test as base  # noqa: E402


def fail(session, msg):
    print(f"uv5 sessions test FAILED: {msg}")
    print(f"last lines: {[l[:80] for l in session.seen[-8:]]}")
    session.p.kill()
    sys.exit(1)


base.fail = fail


def check_quota_session(s):
    """QDEF1: alice's quota (32 MiB, 16 processes) bounds her programs and nothing else does. A process bomb is refused with -15 and so is a thread bomb
    (by the session's kernel bytes: no count of threads limits it), a memory hog stops at no more than 32 MiB, a queued-data hog queues no more in messages than an
    eighth of it (4 MiB of IPC bytes) and no more in sockets than its kernel bytes (16 MiB, 1 MiB for each of 16 processes: a socket's data is
    its maker's kernel bytes, OD429), each the same the second time, and a pipe works after them."""
    lines = []
    while True:
        l = s.next_line("the quota session")
        if l == b"quota status 0":
            break
        if l.startswith(b"quota| ") and l[7:].strip():
            lines.append(l[7:])
        elif not l.startswith(b"quota| "):
            fail(s, f"unexpected line in the quota session: {l!r}")
    text = b"\n".join(lines)
    m = re.search(rb'"bomb: process_create: 0","bomb: more processes: refused with -15","bomb: threads: (\d+) then -15"' , text)
    if not m:
        fail(s, f"the bombs: expected processes and threads refused with -15 in {text[:300]!r}")
    print(f"quota session: {m.group(1).decode()} threads before the quota", flush=True)
    hogs = re.findall(rb"hog: refused at (\d+) MiB", text)
    if len(hogs) != 2 or hogs[0] != hogs[1] or not 1 <= int(hogs[0]) <= 32:
        fail(s, f"the hog: wanted the same figure twice, at no more than 32 MiB, got {hogs}")
    if text.count(b"survived") != 1:
        fail(s, "the shell did not survive the hog")
    ipc = re.findall(rb'"ipchog: queued (\d+) KiB in messages","ipchog: queued (\d+) KiB in sockets","ipchog: made (\d+) events"', text)
    # The message figure is exact, and close to its limit (the limit is what stopped it). The other two are what was left of the session's kernel bytes, and
    # that moves in steps of 4096 bytes from run to run (T388, unexplained): two such steps are 8 KiB of socket data, or about 16 events at ~512 bytes each.
    # A leak between the runs of more than ~8 KiB still fails.
    if len(ipc) != 2 or ipc[0][0] != ipc[1][0] or not 3072 <= int(ipc[0][0]) <= 4096 \
            or abs(int(ipc[0][1]) - int(ipc[1][1])) > 8 or not 1 <= int(ipc[0][1]) <= 16384 \
            or abs(int(ipc[0][2]) - int(ipc[1][2])) > 16:
        fail(s, f"ipchog: wanted the same figures twice (messages at 3072 to 4096 KiB, sockets at no more than 16384 KiB within 8, events within 16), got {ipc}")
    pf = re.findall(rb'procfd: refused at (\d+) \S+: Disk quota exceeded', text)
    if len(pf) != 1 or not 2 <= int(pf[0]) <= 300:
        fail(s, f"procfd: wanted one program refused by its /proc account with the quota message at 2 to 300 files, got {pf} in {text[-400:]!r}")
    if text.count(b"alice's secret") != 3:
        fail(s, "a pipeline did not work right after ipchog")


def main():
    s = base.Session(sys.argv[1])
    s.skip_to(base.BANNER, "the banner")
    s.step(b"sessions\n", [b"sessions ready"], "starting the sessions")
    expected = [
        b"alice| alice 1001 /home kilo",
        b"alice| /home",
        b"alice| alice's secret",
        b"alice| alice's secret",
        b'alice| 1 ["cat: /homes/bob/notes.txt: not found"]',
        b'alice| 1 ["cat: /etc/profiles/bob.json: not found"]',
        b"alice| 1",
        b"alice| bin/", b"alice| dev/", b"alice| etc/", b"alice| home/", b"alice| include/", b"alice| lib/",
        b"alice| mnt/", b"alice| run/", b"alice| share/", b"alice| svc/", b"alice| tmp/", b"alice| usr/",
        # /proc lists the session's own programs and nothing else: not the services, not bob's session
        b"alice| PID STATE COMMAND", re.compile(rb"alice\| \d+ R sh"), re.compile(rb"alice\| \d+ R ps"),
        b"alice status 0",
        b"bob| bob 1002",
        b"bob| bob's notes",
        b'bob| 1 ["cat: /homes/alice/secret.txt: not found"]',
        b"bob| 1",
        # a socket session has the machine's clock (FS-SPEC 7): the year is not the monotonic clock's 1970
        re.compile(rb"bob\| 20[2-9]\d"),
        b"bob| PID STATE COMMAND", re.compile(rb"bob\| \d+ R sh"), re.compile(rb"bob\| \d+ R ps"),
        b"bob status 0",
    ]
    for want in expected:
        got = s.next_line("a session's output")
        # (a `ps` row's PID is the machine's: a pattern)
        if not (want.fullmatch(got) if isinstance(want, re.Pattern) else got == want):
            fail(s, f"expected {want!r}, got {got!r}")
    check_quota_session(s)
    expected = [
        b"alice2| started",
        b"alice2| spinning",
        b"job processes while open: 5 or more",
        b"job processes after close: 0",
    ]
    for want in expected:
        got = s.next_line("a session's output")
        if got != want:
            fail(s, f"expected {want!r}, got {got!r}")
    for want in [b"##TEST interactive_init_exits_cleanly PASS",
                 b"##TEST interactive_no_input_was_dropped PASS",
                 b"##TEST interactive_nothing_survives_init PASS",
                 b"##TEST interactive_no_kernel_thread_survives PASS"]:
        got = s.next_line("the verdict lines")
        if got != want:
            fail(s, f"verdict: expected {want!r}, got {got!r}")
    done = s.next_line("##DONE")
    if not done.startswith(b"##DONE ") or not done.endswith(b" fail=0"):
        fail(s, f"no clean ##DONE line: {done!r}")
    try:
        rc = s.p.wait(timeout=30)
    except Exception:
        fail(s, "QEMU did not exit")
    if rc != 0:
        fail(s, f"QEMU exit status {rc}")
    print("uv5 sessions test passed")


if __name__ == "__main__":
    if "--break-expectation" in sys.argv:
        orig = base.Session.step

        def step(self, send, want, what):
            return orig(self, send, [b"sessions not ready"] if what == "starting the sessions" else want, what)

        base.Session.step = step
    main()
