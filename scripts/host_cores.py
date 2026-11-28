#!/usr/bin/env python3
"""No more harts in flight than the host has cores (OD183, the owner's answer to Q-HOSTCORES, 2026-11-28).

    host_cores.py --self-test        the rule, the parsing of QEMU's command lines and the packing, on made-up hosts (no emulator)
    host_cores.py --cap N LABEL      print min(N, the host's cores) for a target that fits its hart count to the host, and say
                                     loudly on stderr when it was cut (`make os-boot-test-checked`'s eight-hart boot)
    host_cores.py --exec QEMU ARG... check the rule under the lock and exec QEMU in place of this process (`make os-run`,
                                     `make os-release-run`: an interactive boot is counted like any other)

Why. The big kernel lock is a FIFO ticket lock (OD95). With more harts in flight than the host has cores, each hand-over waits until
the host runs the vCPU thread whose turn it is, and the guest's time runs unevenly against the host clock: lock-heavy tests run up to a
thousand times slower, boots stall and timing tests fail, for reasons that are not kernel defects (T266, "Fixer (2026-11-28)").

The rule. A boot is refused before its QEMU starts when the host threads it needs, added to those of the `qemu-system-riscv64`
processes already running on the machine, would exceed the host's cores. The refusal names the rule, the harts asked for, the harts in
flight (with their pids) and the cores, and the harness exits with status 3 (REFUSED), so a caller (`scripts/chaos.py`) can tell it
from a failed boot. A boot needs one host thread per hart, except that under instruction counting (`-icount`, and record and replay,
which uses it) QEMU runs every hart on one thread, and `-machine none` (the lossy relay's slirp) runs none.

    * The host's cores: `os.sched_getaffinity(0)` where it exists (Linux: the cores this process may run on), else `os.cpu_count()`.
    * The harts in flight: every `qemu-system-riscv64` process on the machine, read from `/proc/<pid>/cmdline` where there is a
      `/proc` and from `ps` otherwise, whoever started it (another harness, another checkout, a `make os-run` by hand). A count that
      cannot be made refuses the boot: there is no silent pass.
    * The race: `spawn()` takes an exclusive lock on a file shared by every checkout on the machine
      (`/tmp/riscv-os-qemu-admission.lock`, else the temp directory) from the count until QEMU has been exec'd, so two boots that start
      at once cannot both count the other as absent.

The override. `OS_ALLOW_OVERCOMMIT=1` lets an overcommitted boot run, for an experiment (reproducing T266's slowdown, say). The
harness then prints, when the boot starts and again at the end of the run, that the run is overcommitted and that its timing results
are not evidence.
"""

import os
import re
import subprocess
import sys

QEMU = "qemu-system-riscv64"
OVERRIDE = "OS_ALLOW_OVERCOMMIT"
REFUSED = 3  # the exit status of a boot the rule refused (os_boot_test.py exits 0, 1 or 2 otherwise)
RULE = "OD183: no more harts in flight than the host has cores"
# the warnings of the overcommitted boots of this process, for the harness to repeat at the end of its run
WARNINGS = []


def _say_warnings_last():
    """OD183: an overcommitted run says so last as well as first, where a reader of its result looks (every script that boots)."""
    for w in dict.fromkeys(WARNINGS):
        print(f"note: {w}", flush=True)


import atexit  # noqa: E402
atexit.register(_say_warnings_last)


def host_cores():
    """The cores this process may run on."""
    try:
        return len(os.sched_getaffinity(0))
    except AttributeError:
        return os.cpu_count() or 1


def overridden(env=None):
    return (env if env is not None else os.environ).get(OVERRIDE, "") == "1"


def smp_harts(value):
    """The harts of a `-smp` value: `8`, `4,sockets=1`, `cpus=8`, `maxcpus=4` (QEMU then starts maxcpus), `sockets=2,cores=2`
    (the product, as QEMU computes it)."""
    parts = value.split(",")
    if parts[0].isdigit():
        return int(parts[0])
    opts = dict(p.split("=", 1) for p in parts if "=" in p)
    for k in ("cpus", "maxcpus"):
        if opts.get(k, "").isdigit():
            return int(opts[k])
    n = 1
    for k in ("sockets", "dies", "clusters", "cores", "threads"):
        if opts.get(k, "").isdigit():
            n *= int(opts[k])
    return n


def threads_of(argv):
    """(harts, host threads) of a QEMU command line, given as its words."""
    harts, single, none = 1, False, False
    for i, w in enumerate(argv):
        nxt = argv[i + 1] if i + 1 < len(argv) else ""
        if w == "-smp":
            harts = smp_harts(nxt)
        elif w == "-icount":
            single = True
        elif w == "-accel" and "thread=single" in nxt:
            single = True
        elif w in ("-machine", "-M") and nxt.split(",")[0] == "none":
            none = True
    if none:
        return 0, 0
    return harts, (1 if single else harts)


def parse_ps(comm_text, args_text):
    """[(pid, harts, host threads)] of the QEMU processes, from `ps -o pid=,comm=` (which program each process runs: the emulator is
    the one whose program is named qemu-system-riscv64, not one that has the name among its arguments) and `ps -o pid=,args=` (its
    command line, which `ps` joins with spaces: the arguments are what follows the program's own path, which may hold a space)."""
    progs = {}
    for line in comm_text.splitlines():
        m = re.match(r"\s*(\d+)\s+(.*?)\s*$", line)
        if m and os.path.basename(m.group(2)) == QEMU:
            progs[int(m.group(1))] = m.group(2)
    out = []
    for line in args_text.splitlines():
        m = re.match(r"\s*(\d+)\s+(.*)$", line)
        if not m or int(m.group(1)) not in progs:
            continue
        args = m.group(2)
        prog = progs[int(m.group(1))]
        if args.startswith(prog):
            rest = args[len(prog):]
        else:  # (run by a bare name or a relative path: the first word is the program)
            rest = args.split(None, 1)[1] if len(args.split(None, 1)) == 2 else ""
        out.append((int(m.group(1)), *threads_of(rest.split())))
    return out


def in_flight():
    """[(pid, harts, host threads)] of the QEMU processes running on this machine. SystemExit(REFUSED) when they cannot be counted."""
    found = []
    if os.path.isdir("/proc/self"):
        for name in os.listdir("/proc"):
            if not name.isdigit():
                continue
            try:
                with open(f"/proc/{name}/cmdline", "rb") as f:
                    argv = [w.decode(errors="replace") for w in f.read().split(b"\0") if w]
            except OSError:
                continue  # (it ended while we looked, or is not ours to read)
            if argv and os.path.basename(argv[0]) == QEMU:
                found.append((int(name), *threads_of(argv[1:])))
        return found
    texts = []
    for fields in ("pid=,comm=", "pid=,args="):
        try:
            r = subprocess.run(["ps", "axww", "-o", fields], capture_output=True, text=True, timeout=30)
        except (OSError, subprocess.TimeoutExpired) as e:
            refuse(f"cannot count the harts in flight on this host ({e}), so the boot is refused ({RULE})")
        if r.returncode != 0:
            refuse(f"cannot count the harts in flight on this host (`ps` exited {r.returncode}: {r.stderr.strip()[:200]}), "
                   f"so the boot is refused ({RULE})")
        texts.append(r.stdout)
    return parse_ps(*texts)


def decide(asked, flight, cores, override, others=()):
    """The rule: (allowed, message). `asked` and `flight` are host threads (harts, or one for a boot under instruction counting);
    `others` the (pid, harts, threads) of the boots in flight, for the message. No message when the boot fits."""
    total = asked + flight
    if total <= cores:
        return True, None
    who = ", ".join(f"pid {p}: {h} harts" + ("" if t == h else f" on {t} thread{'s' if t != 1 else ''}") for p, h, t in others)
    what = (f"this boot asks for {asked} harts and {flight} {'is' if flight == 1 else 'are'} in flight in other boots on this host"
            + (f" ({who})" if who else "") + f": {total} harts on a host with {cores} cores")
    why = ("with more harts than cores each hand-over of the big lock waits for the host to run the next hart, so boots stall and "
           "timing tests fail for no fault of the kernel (T266, Q-HOSTCORES)")
    if override:
        return True, (f"OVERCOMMITTED ({OVERRIDE}=1): {what}. The rule ({RULE}) is overridden for an experiment: {why}, so the "
                      "timing results of this run are not evidence")
    return False, (f"refused ({RULE}): {what}; {why}. Run fewer harts, or wait for the other boots to end; {OVERRIDE}=1 runs it "
                   "anyway for an experiment, whose timing results are not evidence")


def refuse(message):
    print(f"boot {message}", file=sys.stderr, flush=True)
    raise SystemExit(REFUSED)


def check(argv, cores=None, scan=None, env=None, warn=True):
    """Apply the rule to a boot about to start with command line `argv` (its first word the emulator); SystemExit(REFUSED) when
    refused, a printed and remembered warning when overridden (`warn`: an early look before anything starts says nothing then, as
    `spawn()` will). `cores` and `scan` stand in for the host's in the self-test."""
    _, asked = threads_of(argv[1:])
    others = [o for o in (scan if scan is not None else in_flight)() if o[2] > 0]
    ok, msg = decide(asked, sum(t for _, _, t in others), host_cores() if cores is None else cores, overridden(env), others)
    if not ok:
        refuse(msg)
    if msg and warn:
        if msg not in WARNINGS:
            WARNINGS.append(msg)
        print(f"boot {msg}", file=sys.stderr, flush=True)
    return msg


def _lock_file():
    import tempfile
    for d in ("/tmp", tempfile.gettempdir()):
        path = os.path.join(d, "riscv-os-qemu-admission.lock")
        try:
            # (readable and writable by every user, so another user's boots share it; flock needs no write access to an existing one)
            fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o666)
            try:
                os.fchmod(fd, 0o666)
            except OSError:
                pass  # (another user's file)
            return os.fdopen(fd, "r+")
        except OSError:
            try:
                return open(path, "r")
            except OSError:
                continue
    refuse("cannot open the admission lock in /tmp or the temp directory, so the count of harts in flight could race "
           f"({RULE})")


def spawn(argv, **kw):
    """`subprocess.Popen(argv, **kw)` for a QEMU boot, under the rule: counted, decided and exec'd under one lock."""
    import fcntl
    with _lock_file() as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            check(argv)
            # (Popen returns once the child has exec'd QEMU, so the next boot's count sees it)
            return subprocess.Popen(argv, **kw)
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)


def pick(pending, flight, budget):
    """The scheduler of several boots on one host (`chaos.py`): the index of the boot of `pending` ((group, host threads) in the
    order they should run; a group is a seed) to start beside `flight` threads in a budget of `budget`, or None to wait for one to end.
    It is the first that fits among the boots of the first pending group and the next, so a small boot may go ahead of a large one
    that does not fit yet, but the large one is never passed by more than a group's worth and cannot starve. With nothing in flight
    the first boot always runs, so a boot larger than the budget (only with the override) runs alone instead of never."""
    if not pending:
        return None
    for i, (group, t) in enumerate(pending):
        if group > pending[0][0] + 1:
            break
        if flight + t <= budget:
            return i
    return 0 if flight == 0 else None


def cap(n, label, cores=None, env=None):
    """min(n, cores), saying so on stderr when it cuts; n itself under the override, with the warning."""
    cores = host_cores() if cores is None else cores
    if n <= cores:
        return n
    if overridden(env):
        print(f"{label}: OVERCOMMITTED ({OVERRIDE}=1): {n} harts on a host with {cores} cores; the timing results of this run are "
              f"not evidence ({RULE})", file=sys.stderr, flush=True)
        return n
    print(f"{label}: runs at {cores} harts, not {n}: this host has {cores} cores and a boot may not have more harts than cores "
          f"({RULE}); the {n}-hart run needs a host with {n} cores or more", file=sys.stderr, flush=True)
    return cores


def self_test():
    results = {}
    # the rule
    ok, msg = decide(8, 0, 4, False)
    results["8 harts on a 4-core host are refused, naming the rule, the harts and the cores"] = (
        not ok and "OD183" in msg and "asks for 8 harts" in msg and "4 cores" in msg)
    ok, msg = decide(4, 0, 4, False)
    results["4 harts on 4 cores are allowed"] = ok and msg is None
    ok, msg = decide(4, 4, 8, False)
    results["4 harts beside 4 in flight on 8 cores are allowed"] = ok and msg is None
    ok, msg = decide(4, 2, 4, False, [(77, 2, 2)])
    results["4 harts beside 2 in flight on 4 cores are refused, naming the other boot"] = (
        not ok and "2 are in flight" in msg and "pid 77: 2 harts" in msg)
    ok, msg = decide(4, 2, 4, True)
    results["the override allows it and says the run is overcommitted and not evidence"] = (
        ok and "OVERCOMMITTED" in (msg or "") and "not evidence" in (msg or ""))
    # the check, end to end, on a made-up host
    def check_status(argv, cores, others, env):
        try:
            return check(argv, cores=cores, scan=lambda: others, env=env)
        except SystemExit as e:
            return e.code
    WARNINGS.clear()
    results["a refused boot exits with REFUSED"] = check_status([QEMU, "-smp", "8"], 4, [], {}) == REFUSED
    results["an instruction-counted boot of 8 harts needs one thread"] = check_status([QEMU, "-smp", "8", "-icount", "shift=4"], 4, [], {}) is None
    results["the lossy relay's slirp is not counted"] = check_status([QEMU, "-smp", "4"], 4, [(5, 0, 0)], {}) is None
    results["an overridden check is remembered"] = (
        "OVERCOMMITTED" in (check_status([QEMU, "-smp", "4"], 4, [(5, 2, 2)], {OVERRIDE: "1"}) or "") and len(WARNINGS) == 1)
    results["only OS_ALLOW_OVERCOMMIT=1 overrides"] = check_status([QEMU, "-smp", "4"], 4, [(5, 2, 2)], {OVERRIDE: "yes"}) == REFUSED
    WARNINGS.clear()
    # what a command line asks for
    results["-smp forms"] = [smp_harts(v) for v in ("8", "4,sockets=1", "cpus=6", "sockets=2,cores=2", "maxcpus=4",
                                                       "cores=4,maxcpus=8", "sockets=1")] == [8, 4, 6, 4, 4, 8, 1]
    results["no -smp is one hart"] = threads_of(["-machine", "virt"]) == (1, 1)
    results["record and replay run on one thread"] = threads_of(["-smp", "8", "-icount", "shift=1,rr=record,rrfile=x"]) == (8, 1)
    results["-machine none runs no hart"] = threads_of(["-machine", "none", "-netdev", "user,id=u0"]) == (0, 0)
    comm = (f"  101 /opt/homebrew/bin/{QEMU}\n  102 {QEMU}\n  103 /usr/bin/python3\n  104 /usr/bin/{QEMU}-wrapper\n"
            f"  105 {QEMU}\n  106 /Applications/My Tools/bin/{QEMU}\n  107 /usr/bin/lldb\n")
    args = (f"  101 /opt/homebrew/bin/{QEMU} -machine virt -smp 8 -kernel k\n"
            f"  102 {QEMU} -machine none -nographic\n"
            f"  103 python3 x.py /usr/bin/{QEMU} -smp 4\n"
            f"  104 /usr/bin/{QEMU}-wrapper -smp 4\n"
            f"  105 {QEMU} -icount shift=0,sleep=off -smp 2\n"
            f"  106 /Applications/My Tools/bin/{QEMU} -smp 3\n"
            f"  107 lldb /opt/homebrew/bin/{QEMU} -smp 6\n")
    results["ps output: only QEMU itself, with its harts (a path with a space too; not a program that names it)"] = (
        parse_ps(comm, args) == [(101, 8, 8), (102, 0, 0), (105, 2, 1), (106, 3, 3)])
    results["the scan of this host runs"] = isinstance(in_flight(), list)
    # the packing of several boots on one host
    def schedule(smps, seeds, budget):
        pending, running, worst, order = [(s, n) for s in range(seeds) for n in smps], [], 0, []
        while pending or running:
            i = pick(pending, sum(t for _, t in running), budget)
            if i is None:
                running.pop(0)  # (the oldest boot ends)
                continue
            running.append(pending.pop(i))
            order.append(running[-1])
            worst = max(worst, sum(t for _, t in running))
        return worst, order
    worst, order = schedule([2, 4], 6, 4)
    results["chaos at 2 and 4 harts on 4 cores never exceeds 4, and pairs the 2-hart boots"] = (
        worst == 4 and order[:2] == [(0, 2), (1, 2)])
    results["a 4-hart boot is passed by one group at most"] = all(
        order.index((s, 4)) < order.index((s + 2, 2)) for s in range(4))
    results["chaos at 2, 4 and 8 harts on 10 cores never exceeds 10"] = schedule([2, 4, 8], 5, 10)[0] <= 10
    results["a boot that fits is taken out of order"] = pick([(0, 4), (1, 2)], 2, 4) == 1
    results["but not from two groups on"] = pick([(0, 4), (2, 2)], 2, 4) is None
    results["nothing fits beside a full host"] = pick([(0, 2)], 4, 4) is None
    results["an oversized boot runs alone (the override)"] = pick([(0, 8)], 0, 4) == 0 and pick([(0, 8)], 2, 4) is None
    # chaos.py's own scheduler, with made-up boots (no emulator) on a made-up host of four cores
    chaos = os.path.join(os.path.dirname(os.path.abspath(__file__)), "chaos.py")
    r = subprocess.run([sys.executable, chaos, "none", "1..6", "--dry-run", "--cores", "4"], capture_output=True, text=True,
                       env={k: v for k, v in os.environ.items() if k != OVERRIDE})
    print(r.stdout, end="")
    results["chaos.py --dry-run on 4 cores: every 2- and 4-hart boot ran, none at 8, at most 4 harts in flight"] = (
        r.returncode == 0 and "harts in flight: at most 4 of 4" in r.stdout and "12/12 boots passed" in r.stdout
        and "NOT RUN at 8 harts" in r.stdout and "smp=8" not in r.stdout)
    r = subprocess.run([sys.executable, chaos, "none", "1", "--smp", "2,8", "--dry-run", "--cores", "4"], capture_output=True,
                       text=True, env={k: v for k, v in os.environ.items() if k != OVERRIDE})
    results["chaos.py refuses an explicit 8-hart count on 4 cores"] = r.returncode == REFUSED and "OD183" in r.stderr
    def dry(*args):
        return subprocess.run([sys.executable, chaos, "none", "1..2", "--dry-run", *args], capture_output=True, text=True,
                              env={k: v for k, v in os.environ.items() if k != OVERRIDE})
    r = dry("--cores", "8", "--others", "2")
    results["chaos.py refuses a run whose 8-hart boots do not fit beside 2 harts of other boots on 8 cores"] = (
        r.returncode == REFUSED and "does not fit" in r.stderr and "ok " not in r.stdout)
    r = dry("--cores", "8", "--others", "2", "--smp", "2,4")
    results["but runs its 2- and 4-hart boots in the 6 that are left"] = (
        r.returncode == 0 and "harts in flight: at most 6 of 6" in r.stdout and "4/4 boots passed" in r.stdout)
    r = dry("--cores", "1")
    results["chaos.py refuses a run left with no hart count (one core)"] = r.returncode == REFUSED and "boot nothing" in r.stderr
    # the cap of a target's hart count
    results["the cap cuts 8 to 4 on 4 cores"] = cap(8, "test", cores=4, env={}) == 4
    results["the cap keeps 8 on 10 cores"] = cap(8, "test", cores=10, env={}) == 8
    results["the cap keeps 8 under the override"] = cap(8, "test", cores=4, env={OVERRIDE: "1"}) == 8
    for what, good in results.items():
        print(("ok: " if good else "FAIL: ") + what)
    return 0 if all(results.values()) else 1


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        sys.exit(self_test())
    if len(sys.argv) >= 3 and sys.argv[1] == "--exec" and os.path.basename(sys.argv[2]) == QEMU:
        import fcntl
        lock = _lock_file()
        fcntl.flock(lock, fcntl.LOCK_EX)
        check(sys.argv[2:])
        # (the lock's descriptor is close-on-exec, so it is released once QEMU has replaced this process and the next count sees it)
        atexit.unregister(_say_warnings_last)
        _say_warnings_last()
        sys.stdout.flush()
        os.execvp(sys.argv[2], sys.argv[2:])
    if len(sys.argv) == 4 and sys.argv[1] == "--cap" and sys.argv[2].isdigit():
        print(cap(int(sys.argv[2]), sys.argv[3]))
        sys.exit(0)
    sys.exit(__doc__)
