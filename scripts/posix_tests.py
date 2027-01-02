#!/usr/bin/env python3
"""The Open POSIX Test Suite's `mmap` and `munmap` conformance tests (S11-MMAP), as a transcript oracle.

The sources are fetched by `make fetch-third-party` (name `posixtest`, pinned by sha256). `libc/tests/c/pts.list` names the cases that run
(`mmap/1-1` is `conformance/interfaces/mmap/1-1.c`); `libc/tests/c/pts.c` is the runner. This script builds the runner with the host's compiler,
every case with `main` renamed, runs it, and prints the transcript the OS's `ctest pts` must print line for line.

    posix_tests.py            print the host's transcript
    posix_tests.py --fork     print the host's transcript of the `fork` and `pthread_atfork` cases (the suite's `ctest pts fork`)
    posix_tests.py --list     print the cases (one per line)
    posix_tests.py --pshared  print the host's transcript of the process-shared group (`pts.pshared.list`: the suite's `pthread_*attr_setpshared`, `sem_init`, ... directories; the
                              shell test's `ctest pts pshared`)
    posix_tests.py --pshared-write    write that transcript to `pts.pshared.expected` (once, with the sources fetched and the output read: it is what the shell test then requires)
    posix_tests.py --pshared-c        print the host's transcript of `libc/tests/c/pshared.c` (`ctest pshared`)
    posix_tests.py --malloc-c         print the host's transcript of `libc/tests/c/malloc.c` (`ctest malloc`)
    posix_tests.py --children-c       print the host's transcript of `libc/tests/c/children.c` (`ctest children`, a test of the suite)
    posix_tests.py --fdthreads-c      print the host's transcript of `libc/tests/c/fdthreads.c` (`ctest fdthreads`)
    posix_tests.py --files-c          print the host's transcript of `libc/tests/c/files.c` (`ctest files`)
    posix_tests.py --locks-c          print the host's transcript of `libc/tests/c/locks.c` (`ctest locks all`: every line `ok`, the independent oracle of STR13's locks)
    posix_tests.py --sockets-c        print the host's transcript of `libc/tests/c/sockets_threads.c` (the threaded part of `ctest sockets`)
    posix_tests.py --epoll-c          print the host's transcript of `libc/tests/c/epoll.c` (`ctest epoll`, a test of the suite; a Linux host's)
    posix_tests.py --pollmany-c       print the host's transcript of `libc/tests/c/pollmany.c` (`ctest pollmany`, a test of the suite; a Linux host's)
    posix_tests.py --stdiolock-c      print the host's transcript of `libc/tests/c/stdiolock.c` (`ctest stdiolock`, T52; `stdiolock.expected`)
    posix_tests.py --sigasync-c       print the host's transcript of `libc/tests/c/sigasync.c` (`ctest sigasync run`, SGN4; `sigasync.expected`)
    posix_tests.py --sigrt-c          print the host's transcript of `libc/tests/c/sigrt.c` (`ctest sigrt run`, SGN8; `sigrt.expected`)
    posix_tests.py --sigctx-c         print the host's transcript of `libc/tests/c/sigctx.c` (`ctest sigctx run`; `sigctx.expected`)
    posix_tests.py --cancel-c         print the host's transcript of `libc/tests/c/cancel.c` (`ctest cancel`, SGN4; `cancel.expected`)
    posix_tests.py --faults-c         print the host's transcript of `libc/tests/c/faults.c` (`ctest faults run`, SGN3; `faults.expected`)
    posix_tests.py --eintr-c          print the host's transcript of `libc/tests/c/eintr.c` (`ctest eintr`, SGN2; `eintr.expected`)
    posix_tests.py --fdkinds-c        print the host's transcript of `libc/tests/c/fdkinds.c` (`ctest fdkinds`, a test of the suite; a Linux host's)
    posix_tests.py --inherit-c        print the host's transcripts of `libc/tests/c/inherit.c` (`ctest inherit run` and `actions`, DSC2; a Linux host's)
    posix_tests.py --prefork-c MODE   print the host's transcript of `libc/tests/c/prefork.c` MODE (SKT3: `finish`, `leave`, `serve`, `inetd`, `echo`, `udp`, `udppeer`)
    posix_tests.py --shareflags-c     print the host's transcript of `libc/tests/c/shareflags.c` (`ctest shareflags run`, DSC3; a Linux host's)
    posix_tests.py --pidfd-c          print the host's transcript of `libc/tests/c/pidfd.c` (`ctest pidfd run`, DSC5; a Linux host's: macOS has no `pidfd_open`)
    posix_tests.py --memfd-c          print the host's transcript of `libc/tests/c/memfd.c` (`ctest memfd run`, DSC5; a Linux host's: macOS has no `memfd_create`)
    posix_tests.py --msgs-c           print the host's transcript of `libc/tests/c/msgs.c` (`ctest msgs run`, SKT4; a Linux host's: `msgs.expected`)
    posix_tests.py --msgs-rcvbuf-c    print the host's transcript of `ctest msgs rcvbuf` (SO_RCVBUF holds more than 64 KiB; `msgs_rcvbuf.expected`)
    posix_tests.py --unix-c           print the host's transcript of `libc/tests/c/unix.c` (`ctest unix run`, SKT7; a Linux host's: `unix.expected`)
    posix_tests.py --scm-c            print the host's transcript of `libc/tests/c/scm.c` (`ctest scm run`, SKT8; a Linux host's: `scm.expected`)
    posix_tests.py --pipes-c          print the host's transcript of `libc/tests/c/pipes.c` (`ctest pipes run`, SKT4; a Linux host's: `pipes.expected`)
    posix_tests.py --cloexec-c        print the host's transcript of `libc/tests/c/cloexec.c` (`ctest cloexec flags`, DSC1; a Linux host's)
    posix_tests.py --wait-self-test   (the epic gate, job `host (rest, 2)`) run the programs of the waiting calls on a Linux host and require their committed transcripts
    posix_tests.py --args-c           print the host's transcript of `libc/tests/c/args.c` (`ctest args`, a Linux host's: `args.expected`; `--args-env-c`: `args_env.expected`)
    posix_tests.py --paths-c          print the host's transcript of `libc/tests/c/paths.c` (`ctest paths`, a Linux host's: `paths.expected`)
    posix_tests.py --limits-c         print the host's transcript of `libc/tests/c/limits.c` (`ctest limits`, a Linux host's: `limits.expected`)
    posix_tests.py --rwlock-c         print the host's transcript of `libc/tests/c/rwlock.c` (`ctest rwlock`; a Linux host's: `rwlock.expected`)
    posix_tests.py --tls-c            print the host's transcript of `libc/tests/c/tls.c` (`ctest tls`, DL5; a Linux host's or macOS's: `tls.expected`)
    posix_tests.py --self-test
"""
import atexit
import difflib
import os
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
SRC = os.path.join(ROOT, "third_party", "fetched", "posixtest", "src", "testcases", "open_posix_testsuite")
LIST = os.path.join(ROOT, "libc", "tests", "c", "pts.list")
PSHARED_LIST = os.path.join(ROOT, "libc", "tests", "c", "pts.pshared.list")
PSHARED_SKIPPED = os.path.join(ROOT, "libc", "tests", "c", "pts.pshared.skipped")
PSHARED_EXPECTED = os.path.join(ROOT, "libc", "tests", "c", "pts.pshared.expected")
RUNNER = os.path.join(ROOT, "libc", "tests", "c", "pts.c")
# How the host compiles the Open POSIX sources. They were written before C23 (`bool` as a name, `void f()` for any arguments), and a
# Linux host's gcc takes C23 by default, so the standard is named; `gnu` keeps the headers' feature macros as they were.
CASE_CC = ["cc", "-std=gnu17", "-O1", "-w", "-DSTANDALONE"]


def cases():
    with open(LIST) as f:
        return [l.strip() for l in f if l.strip() and not l.startswith("#")]


def _lines(path):
    if not os.path.exists(path):
        return []
    with open(path) as f:
        return [l.strip() for l in f if l.strip() and not l.lstrip().startswith("#")]


def group_cases(root, entries, skipped):
    """The cases of a group of directories (OF5): `entries` is the lines of `pts.pshared.list` (a directory of `root`'s `conformance/interfaces`; `?DIR` is optional) and
    `skipped` the lines of `pts.pshared.skipped` (the first word of each is a case). A case is `DIR/NAME` for each `NAME.c` in a directory, sorted, that is not skipped;
    an entry with a `/` is that one case.
    `init/build.rs`'s `pts_group` is the same rule. A required directory that is not there is an error."""
    skip = {l.split()[0] for l in skipped}
    out = []
    for e in entries:
        d = e.lstrip("?")
        if "/" in d:
            if d not in skip and os.path.isfile(os.path.join(root, "conformance", "interfaces", d + ".c")):
                out.append(d)
            continue
        path = os.path.join(root, "conformance", "interfaces", d)
        if not os.path.isdir(path):
            if e.startswith("?"):
                continue
            raise SystemExit(f"pts.pshared.list names {d}, which the suite does not have")
        out.extend(sorted(f"{d}/{n[:-2]}" for n in os.listdir(path) if n.endswith(".c") and f"{d}/{n[:-2]}" not in skip))
    return out


def pshared_cases():
    return group_cases(SRC, _lines(PSHARED_LIST), _lines(PSHARED_SKIPPED))


def fetched():
    return os.path.isdir(os.path.join(SRC, "conformance", "interfaces", "mmap"))


def write_sources(d, names):
    """The wrapper of each case (`main` renamed, the test's source included) and the table, in directory `d`; the file names."""
    files = []
    rows = []
    for i, n in enumerate(names):
        path = os.path.join(SRC, "conformance", "interfaces", n + ".c")
        w = os.path.join(d, f"pts_case_{i}.c")
        with open(w, "w") as f:
            # (the framework's `output` stamps each line with the time: with no `localtime` it prints `[??:??:??]`, the same on every run)
            f.write(f'#include <time.h>\n#define localtime(t) ((struct tm *)0)\n#define main pts_main_{i}\n#include "{path}"\n#undef main\n')
        files.append(w)
        rows.append((n, f"pts_main_{i}"))
    t = os.path.join(d, "pts_table.c")
    with open(t, "w") as f:
        for _, sym in rows:
            f.write(f"int {sym}(void);\n")
        f.write("struct pts_case { const char *name; int (*fn)(void); };\n")
        f.write("const struct pts_case pts_cases[] = {\n")
        for n, sym in rows:
            f.write(f'    {{"{n}", {sym}}},\n')
        f.write("};\n")
        f.write(f"const int pts_ncases = {len(rows)};\n")
    files.append(t)
    return files


# The process groups of the host programs that are running (each id is its leading shell's). `host_run` may be called from any thread (the
# shell test builds its transcripts in a daemon thread, whose `finally` does not run if the interpreter ends first), so the groups are
# also ended when the interpreter exits and on SIGTERM; no program starts after that.
_groups = set()
_groups_lock = threading.RLock()  # (reentrant: the SIGTERM handler may interrupt the main thread while it holds the lock)
_closing = False  # the runner is ending
_starting = False  # the main thread is between a start and its entry: a SIGTERM met there waits in `_pending`
_pending = None


def _end_group(pgrp):
    """Kill until the group is empty: one `killpg` may miss a child that a member is forking just then (seen on macOS)."""
    for _ in range(50):  # (bounded: a zombie that is not reaped keeps a Linux group in being)
        try:
            os.killpg(pgrp, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            return  # (nobody is left; macOS says EPERM of a group of zombies)
        time.sleep(0.002)


def _end_all_groups():
    global _closing
    with _groups_lock:
        _closing = True  # (daemon threads run on after this)
        for pgrp in list(_groups):
            _end_group(pgrp)


def _terminated(num, _frame):
    global _pending
    if _starting:
        _pending = num  # (the group is not entered yet: `host_run` calls again once it is)
        return
    _end_all_groups()
    signal.signal(num, signal.SIG_DFL)
    os.kill(os.getpid(), num)


atexit.register(_end_all_groups)
# (only the main thread may set a handler; one that somebody else set is left alone)
if threading.current_thread() is threading.main_thread() and signal.getsignal(signal.SIGTERM) == signal.SIG_DFL:
    signal.signal(signal.SIGTERM, _terminated)


def host_run(cmd, timeout, cwd):
    """`subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, cwd=cwd)` for a host test program, which may fork: it runs in a
    process group of its own, and that whole group is ended afterwards, whatever happened. (The output goes to files, so that a child left
    behind holds no pipe open. A shell leads the group, so that the program is no group leader and may call `setsid`; a program ended by
    signal N is reported as 128 + N.)"""
    global _starting
    main = threading.current_thread() is threading.main_thread()
    # (`preexec_fn` may deadlock the child of a process with threads; Python 3.9, macOS's own, has nothing else)
    group = {"process_group": 0} if sys.version_info >= (3, 11) else {"preexec_fn": os.setpgrp}
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        with _groups_lock:  # (so that no exit falls between the start and the entry)
            if _closing:
                raise RuntimeError("the runner is ending: no host program starts now")
            if main:
                _starting = True
            try:
                p = subprocess.Popen(["/bin/sh", "-c", '"$0" "$@"; exit $?', *cmd], stdin=subprocess.DEVNULL, stdout=out, stderr=err, cwd=cwd, **group)
                _groups.add(p.pid)
            finally:
                if main:
                    _starting = False
                    if _pending is not None:
                        _terminated(_pending, None)
        expired = False
        try:
            p.wait(timeout)
        except subprocess.TimeoutExpired:
            expired = True
        finally:
            with _groups_lock:
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
                p.wait()  # (the leader is reaped first: as a zombie it would keep the group in being)
                _end_group(p.pid)
                _groups.discard(p.pid)

        def text(f):
            f.seek(0)
            return f.read().decode(errors="replace")

        if expired:
            raise subprocess.TimeoutExpired(cmd, timeout, text(out), text(err))
        return subprocess.CompletedProcess(cmd, p.returncode, text(out), text(err))


def host_run_self_test():
    """`host_run` works from any thread, and what it started is gone when the runner returns, times out, exits with the thread still at
    work, or is sent SIGTERM."""

    def gone(pid):
        for _ in range(100):
            # (`ps`: a zombie that nobody has reaped yet is no process left behind)
            state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
            if not state or state.startswith("Z"):
                return True
            time.sleep(0.05)
        os.kill(pid, signal.SIGKILL)
        return False

    with tempfile.TemporaryDirectory() as d:
        got = []
        t = threading.Thread(target=lambda: got.append(host_run(["/bin/sh", "-c", "sleep 30 & echo $!"], timeout=10, cwd=d)), daemon=True)
        t.start()
        t.join(20)
        assert got and got[0].returncode == 0, "host_run from a thread that is not the main one"
        assert gone(int(got[0].stdout)), "the child of a program that ended is left behind"
        # a runner of its own, which ends while its program runs
        runner = (
            "import os, sys, threading, time\n"
            "sys.path.insert(0, sys.argv[1])\n"
            "import posix_tests\n"
            "def run():\n"
            "    posix_tests.host_run(['/bin/sh', '-c', 'sleep 30 & echo $! > pid.new; mv pid.new pid; wait'], timeout=60, cwd='.')\n"
            "if sys.argv[2] != 'main':\n"
            "    threading.Thread(target=run, daemon=True).start()\n"
            "else:\n"
            "    run()\n"
            "for _ in range(600):\n"
            "    if os.path.exists('pid') and sys.argv[2] == 'exit':\n"
            "        sys.exit(3)\n"
            "    time.sleep(0.05)\n"
        )
        pidfile = os.path.join(d, "pid")
        for how, status in (("exit", 3), ("term", -signal.SIGTERM), ("main", -signal.SIGTERM)):
            if os.path.exists(pidfile):
                os.remove(pidfile)
            p = subprocess.Popen([sys.executable, "-c", runner, os.path.dirname(os.path.abspath(__file__)), how], cwd=d)
            try:
                for _ in range(200):
                    if os.path.exists(pidfile) or p.poll() is not None:
                        break
                    time.sleep(0.05)
                assert os.path.exists(pidfile), f"{how}: the runner's program did not start"
                if how != "exit":
                    p.terminate()
                assert p.wait(20) == status, f"{how}: the runner ended with {p.returncode}"
            finally:
                p.kill()
                p.wait()
            with open(pidfile) as f:
                assert gone(int(f.read())), f"{how}: a process is left behind"


def host_transcript(forks=False, pshared=False):
    names = cases() + (pshared_cases() if pshared else [])
    with tempfile.TemporaryDirectory() as d:
        files = write_sources(d, names)
        exe = os.path.join(d, "pts_host")
        cmd = CASE_CC + ["-I", os.path.join(SRC, "include"), "-o", exe, RUNNER] + files + ["-lpthread"]
        cc = subprocess.run(cmd, capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host oracle: " + cc.stderr[-600:])
        group = ["fork"] if forks else ["pshared"] if pshared else []
        run = host_run([exe, "pts"] + group, timeout=300, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host oracle exited {run.returncode}: {run.stdout[-300:]}")
        return run.stdout.splitlines()


def linux():
    return sys.platform.startswith("linux")


def host_mmap_transcript():
    """`libc/tests/c/mmap.c` built and run on the host, as `mmap_host mmap`: the transcript `ctest mmap` must print."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "mmap_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "mmap.c")], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host mmap program: " + cc.stderr[-600:])
        run = host_run([exe, "mmap"], timeout=120, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host mmap program exited {run.returncode}: {run.stdout[-300:]}")
        return run.stdout.splitlines()


def committed(name):
    with open(os.path.join(ROOT, "libc", "tests", "c", name)) as f:
        return f.read().splitlines()


def must_print(name, want, live, hint="\n(regenerate it from the host's output)"):
    """The host's run `live` must be the committed `name` (`want`), line for line. What differs is shown as a unified diff, so that a line missing,
    repeated or out of order is seen (the lines only one side has would show none of the three)."""
    if live == want:
        return
    diff = difflib.unified_diff(want, live, fromfile=f"committed libc/tests/c/{name}", tofile="what this host prints", lineterm="")
    raise SystemExit(f"{name} is not what the host prints:\n" + "\n".join(diff) + hint)


def mmap_expected():
    """What `ctest mmap` must print. On a Linux host (CI) the program is built and run there, and must agree with the committed `mmap.expected`
    (so the file cannot go stale); on any other host (an Apple host has other page sizes and other errors) the committed file is the transcript."""
    want = committed("mmap.expected")
    if linux():
        live = host_mmap_transcript()
        must_print("mmap.expected", want, live)
    return want


def pts_expected(forks=False):
    """The Open POSIX Test Suite transcript `ctest pts` (`ctest pts fork` for the cases of `fork` and `pthread_atfork`, which the suite runs, S11-FORK)
    must print: live from the host on Linux (and then equal to the committed `pts.expected`, or `pts.fork.expected`, which other hosts use: an Apple
    host fails `mmap/5-1` and `mmap/23-1`, whose expectations are Linux's)."""
    name = "pts.fork.expected" if forks else "pts.expected"
    want = committed(name)
    if linux():
        live = host_transcript(forks)
        must_print(name, want, live, hint="")
    return want


def host_pshared_c_transcript():
    """`libc/tests/c/pshared.c` built and run on the host: the transcript `ctest pshared` must print."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "pshared_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "pshared.c"), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host pshared program: " + cc.stderr[-600:])
        run = host_run([exe], timeout=300, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host pshared program exited {run.returncode}: {run.stdout[-600:]}")
        return run.stdout.splitlines()


def pshared_c_expected():
    """What `ctest pshared` must print: on a Linux host (CI) the program is built and run there and must agree with the committed `pshared.expected` (so the file cannot go
    stale); on another host (Apple's has no barriers, robust mutexes or unnamed process-shared semaphores) the committed file is the transcript."""
    want = committed("pshared.expected")
    if linux():
        live = host_pshared_c_transcript()
        must_print("pshared.expected", want, live)
    return want


def host_malloc_c_transcript():
    """`libc/tests/c/malloc.c` built and run on the host: the transcript `ctest malloc` must print (LSC1)."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "malloc_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "malloc.c"), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host malloc program: " + cc.stderr[-600:])
        run = host_run([exe], timeout=300, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host malloc program exited {run.returncode}: {run.stdout[-600:]}")
        return run.stdout.splitlines()


def malloc_c_expected():
    """What `ctest malloc` must print: `malloc.expected`, which the host's run must still agree with."""
    want = committed("malloc.expected")
    live = host_malloc_c_transcript()
    must_print("malloc.expected", want, live)
    return want


def host_fdthreads_c_transcript():
    """`libc/tests/c/fdthreads.c` built and run on the host: the transcript `ctest fdthreads` must print (LSC2)."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "fdthreads_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "fdthreads.c"), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host fdthreads program: " + cc.stderr[-600:])
        run = host_run([exe], timeout=60, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host fdthreads program exited {run.returncode}: {run.stdout[-600:]}")
        return run.stdout.splitlines()


def fdthreads_c_expected():
    """What `ctest fdthreads` must print: `fdthreads.expected`, which the host's run must still agree with."""
    want = committed("fdthreads.expected")
    live = host_fdthreads_c_transcript()
    must_print("fdthreads.expected", want, live)
    return want


def host_files_c_transcript():
    """`libc/tests/c/files.c` built and run on the host: the transcript `ctest files` must print (SIO4)."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "files_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "files.c")], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host files program: " + cc.stderr[-600:])
        run = host_run([exe, "files", d], timeout=60, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host files program exited {run.returncode}: {run.stdout[-600:]}")
        return run.stdout.splitlines()


def host_locks_c_transcript():
    """`libc/tests/c/locks.c` built and run on the host (STR13): its transcript, in which every line is `ok` (the OS's run of each case must exit 0)."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "locks_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "locks.c"), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host locks program: " + cc.stderr[-600:])
        run = host_run([exe, "all", d], timeout=120, cwd=d)
        lines = run.stdout.splitlines()
        if run.returncode != 0 or any(l.startswith("FAIL") for l in lines):
            raise SystemExit(f"the host locks program exited {run.returncode}: {run.stdout[-900:]}")
        return lines


def files_c_expected():
    """What `ctest files` must print: `files.expected`, which the host's run must still agree with."""
    want = committed("files.expected")
    live = host_files_c_transcript()
    must_print("files.expected", want, live)
    return want


def host_sockets_c_transcript():
    """`libc/tests/c/sockets_threads.c` built and run on the host: what that part of `ctest sockets` must print (LSC4)."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "sockets_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "sockets_threads.c"), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host sockets program: " + cc.stderr[-600:])
        run = host_run([exe], timeout=60, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host sockets program exited {run.returncode}: {run.stdout[-600:]}")
        return run.stdout.splitlines()


def sockets_c_expected():
    """`sockets_threads.expected`, which the suite compares `ctest sockets` with and which the host's run must still agree with."""
    want = committed("sockets_threads.expected")
    live = host_sockets_c_transcript()
    must_print("sockets_threads.expected", want, live)
    return want


def host_wait_c_transcript(name, *args):
    """`libc/tests/c/<name>.c` (`epoll`, `pollmany`, `fdkinds`, `limits`) built and run on a Linux host: the transcript `ctest <name>` must print (EPL1)."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, name + "_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", name + ".c"), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit(f"could not build the host {name} program: " + cc.stderr[-600:])
        try:
            run = host_run([exe, *args], timeout=60, cwd=d)
        except subprocess.TimeoutExpired as e:
            # (what it printed before it stopped says where: a hang is a failure that names its line)
            out = e.stdout.decode(errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or "")
            raise SystemExit(f"the host {name} program did not end in 60 s; it had printed:\n{out[-1500:]}")
        if run.returncode != 0:
            bad = "\n".join(l for l in run.stdout.splitlines() if l.startswith("FAIL"))
            raise SystemExit(f"the host {name} program exited {run.returncode}: {bad}\n{run.stdout[-600:]}")
        return run.stdout.splitlines()


def wait_c_expected(name, *args, expected=None):
    """`<name>.expected` (or `expected`), which the suite compares `ctest <name> <args>` with and which a Linux host's run (CI) must still agree with
    (another host has no epoll, or answers a closed pipe's other end differently)."""
    expected = expected or name + ".expected"
    want = committed(expected)
    if linux():
        live = host_wait_c_transcript(name, *args)
        must_print(expected, want, live)
    return want


def attempt(unmet, check, *args, **kwargs):
    """`check`, its failure kept in `unmet` instead of raised: a transcript that differs, or a program that does not build or end, does not hide
    the ones after it (each would cost a run of the gate to find)."""
    try:
        check(*args, **kwargs)
    except (SystemExit, subprocess.TimeoutExpired, AssertionError, OSError, UnicodeDecodeError) as e:
        unmet.append(str(e))


PREFORK_MODES = ("finish", "leave", "serve", "inetd", "echo", "udp", "udppeer", "cost", "shutrd", "udpexec")


def wait_self_test():
    """The C programs of the waiting calls (EPL1, EPL2), which a Linux host builds and runs in seconds: the feature gate's part of `--self-test`."""
    unmet = []
    attempt(unmet, wait_c_expected, "epoll")
    # SGN2: every blocking call a handler ends, with and without SA_RESTART (the host is the oracle)
    attempt(unmet, wait_c_expected, "eintr")
    # SGN3: what a fault's handler is given and may do (Linux is the oracle; it is not run on another host)
    attempt(unmet, wait_c_expected, "faults")
    # SGN4: asynchronous delivery and cancellation (Linux is the oracle)
    attempt(unmet, wait_c_expected, "sigasync", "run")
    # `fflush(NULL)` and `exit` blocked on a full pipe, a handler run meanwhile (Linux is the oracle)
    attempt(unmet, wait_c_expected, "sigasync", "fflush", expected="sigfflush.expected")
    # T52: one stream used by several threads (Linux is the oracle)
    attempt(unmet, wait_c_expected, "stdiolock")
    # SGN8: queued real-time signals and `sigqueue` (Linux is the oracle)
    attempt(unmet, wait_c_expected, "sigrt", "run")
    # the context of a handler that its own thread runs (Linux is the oracle)
    attempt(unmet, wait_c_expected, "sigctx", "run")
    attempt(unmet, wait_c_expected, "cancel")
    # SKT5: connected UDP, peek, truncation and the refusal of a closed port (Linux is the oracle)
    attempt(unmet, wait_c_expected, "udp")
    attempt(unmet, wait_c_expected, "pollmany")
    attempt(unmet, wait_c_expected, "pollmany", "spawnin", expected="pipein.expected")
    attempt(unmet, wait_c_expected, "fdkinds")
    # DSC1: close-on-exec on every call that makes a descriptor (the host is the oracle of the bit)
    attempt(unmet, wait_c_expected, "cloexec", "flags", ".")
    # DSC2: a started program's descriptors and file actions (the host is the oracle of what a child inherits)
    attempt(unmet, wait_c_expected, "inherit", "run", "/tmp")
    # DSC3: status flags shared between processes (the host is the oracle)
    attempt(unmet, wait_c_expected, "shareflags", "run")
    # SKT3: sockets across fork, exec and posix_spawn (the host is the oracle; the datagram receive counts system calls only on the OS)
    for mode in PREFORK_MODES:
        attempt(unmet, wait_c_expected, "prefork", mode, expected=f"prefork_{mode}.expected")
    attempt(unmet, wait_c_expected, "inherit", "actions", "/tmp", expected="inherit_actions.expected")
    # DSC5: pidfd_open, waitid and memfd with its seals (Linux is the oracle; the transcripts were written without a Linux host and this is where they meet one)
    attempt(unmet, wait_c_expected, "pidfd", "run")
    attempt(unmet, wait_c_expected, "memfd", "run")
    # SKT4: vectors, messages, peek, FIONREAD and SHUT_RD of a socketpair, UDP and TCP over loopback; pipes (atomic writes, F_SETPIPE_SZ). Linux is the oracle
    attempt(unmet, wait_c_expected, "msgs", "run")
    attempt(unmet, wait_c_expected, "msgs", "msgs", "rcvbuf", expected="msgs_rcvbuf.expected")
    attempt(unmet, wait_c_expected, "pipes", "run")
    # SKT7: AF_UNIX streams, datagrams and sequenced packets by path, abstract name and socketpair (Linux is the oracle; run in /tmp)
    attempt(unmet, wait_c_expected, "unix", "run", "/tmp")
    # SKT8: SCM_RIGHTS over AF_UNIX streams, datagrams and sequenced packets (Linux is the oracle; run in /tmp)
    attempt(unmet, wait_c_expected, "scm", "run", "/tmp")
    attempt(unmet, wait_c_expected, "limits")
    # STR13: the locks program on the host is the oracle of the OS's locks: it must pass there
    attempt(unmet, host_locks_c_transcript)
    # IOL1: paths are Linux's (the host's own PATH_MAX is the oracle)
    attempt(unmet, wait_c_expected, "paths", "paths")
    # LLIM3: the arguments and the environment at Linux's size (the host is Linux: its own ARG_MAX is the transcript's oracle)
    attempt(unmet, wait_c_expected, "args", "args")
    attempt(unmet, wait_c_expected, "args", "args", "env", expected="args_env.expected")
    # (`ctest children` has its stop and continue lines: the host's run of it is the oracle there too)
    attempt(unmet, children_c_expected)
    attempt(unmet, groups_c_expected)
    attempt(unmet, exec_c_expected)
    if unmet:
        raise SystemExit("\n".join(unmet))


def host_rwlock_c_transcript():
    """`libc/tests/c/rwlock.c` built and run on a Linux host: the transcript `ctest rwlock` must print (LSC3)."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "rwlock_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "rwlock.c"), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host rwlock program: " + cc.stderr[-600:])
        run = host_run([exe], timeout=120, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host rwlock program exited {run.returncode}: {run.stdout[-600:]}")
        return run.stdout.splitlines()


def rwlock_c_expected():
    """What `ctest rwlock` must print: `rwlock.expected`, which a Linux host's run (CI) must still agree with (glibc's writer-preferring kind and
    the waiting state the program reads are glibc's: other hosts use the committed file)."""
    want = committed("rwlock.expected")
    if linux():
        live = host_rwlock_c_transcript()
        must_print("rwlock.expected", want, live)
    return want


def host_tls_c_transcript():
    """`libc/tests/c/tls.c` built and run on the host: the transcript `ctest tls` must print (DL5)."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "tls_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "tls.c"), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host tls program: " + cc.stderr[-600:])
        run = host_run([exe], timeout=60, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host tls program exited {run.returncode}: {run.stdout[-600:]}")
        return run.stdout.splitlines()


def tls_c_expected():
    """`tls.expected`, which the suite compares `ctest tls` with and which a Linux host's run (CI) must still agree with."""
    want = committed("tls.expected")
    if linux():
        live = host_tls_c_transcript()
        must_print("tls.expected", want, live)
    return want


def host_children_c_transcript():
    """`libc/tests/c/children.c` built and run on the host: the transcript `ctest children` must print (LSC5)."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "children_host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", "children.c"), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host children program: " + cc.stderr[-600:])
        run = host_run([exe], timeout=60, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host children program exited {run.returncode}: {run.stdout[-600:]}")
        return run.stdout.splitlines()


def children_c_expected():
    """`children.expected`, which the suite compares `ctest children` with and which the host's run must still agree with."""
    want = committed("children.expected")
    live = host_children_c_transcript()
    must_print("children.expected", want, live)
    return want


def groups_c_expected():
    """`groups.expected`, which the suite compares `ctest groups` with and which the host's run must still agree with (SGN7)."""
    want = committed("groups.expected")
    live = host_c_transcript("groups.c")
    must_print("groups.expected", want, live)
    return want


def exec_c_expected():
    """`exec.expected`, which the suite compares each `ctest exec` case with and which the host's run must still agree with (SGN9)."""
    want = committed("exec.expected")
    live = host_c_transcript("exec.c")
    must_print("exec.expected", want, live)


def host_c_transcript(name):
    """A C file of `libc/tests/c` built and run on the host: what its program prints."""
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "host")
        cc = subprocess.run(["cc", "-O1", "-w", "-DSTANDALONE", "-o", exe, os.path.join(ROOT, "libc", "tests", "c", name), "-lpthread"], capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host program: " + cc.stderr[-600:])
        run = host_run([exe], timeout=120, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host program exited {run.returncode}: {run.stdout[-600:]}")
        return run.stdout.splitlines()


def pshared_expected():
    """The transcript `ctest pts pshared` must print, or None while there is none: it is the host's, written once by `--pshared-write` against the fetched suite (the cases are
    `pts.pshared.list`'s directories, minus `pts.pshared.skipped`). On a Linux host it is built live and must equal the committed `pts.pshared.expected`."""
    if not os.path.exists(PSHARED_EXPECTED):
        return None
    want = committed("pts.pshared.expected")
    if linux():
        live = host_transcript(pshared=True)
        must_print("pts.pshared.expected", want, live, hint="")
    return want


def group_self_test():
    """The rule that turns a directory list into cases, on a tree made here (no fetched sources needed): the files of each directory, sorted, minus the skipped; an optional
    directory that is absent is no case and a required one is an error."""
    with tempfile.TemporaryDirectory() as d:
        base = os.path.join(d, "conformance", "interfaces")
        for dirname, files in (("a_dir", ["2-1.c", "1-1.c", "1-2.sh", "1-10.c"]), ("b_dir", ["1-1.c"]), ("empty", [])):
            os.makedirs(os.path.join(base, dirname))
            for f in files:
                open(os.path.join(base, dirname, f), "w").close()
        got = group_cases(d, ["a_dir", "?absent", "b_dir"], ["a_dir/1-1  the reason", "other/1-1  another"])
        assert got == ["a_dir/1-10", "a_dir/2-1", "b_dir/1-1"], got
        assert group_cases(d, ["empty", "?absent"], []) == []
        assert group_cases(d, ["b_dir/1-1", "a_dir/2-1", "a_dir/9-9", "a_dir/1-1"], ["a_dir/1-1  why"]) == ["b_dir/1-1", "a_dir/2-1"]
        try:
            group_cases(d, ["absent"], [])
        except SystemExit:
            pass
        else:
            raise AssertionError("a required directory that is missing was not refused")
    entries = _lines(PSHARED_LIST)
    assert entries and len(set(entries)) == len(entries), "the group's list is empty or names a directory twice"
    for e in entries:
        assert re.fullmatch(r"\??[a-z_0-9]+", e), e
    for l in _lines(PSHARED_SKIPPED):
        assert len(l.split(None, 1)) == 2, f"a skipped case without its reason: {l}"
        assert l.split()[0].split("/")[0] in {e.lstrip("?") for e in entries}, f"a skipped case of a directory that is not listed: {l}"
    # SGN12: the signal and timer groups' lists, which `ctest pts signals` and `ctest pts timers` run by their verdicts: every case left out says why, and no
    # reason is that it waits for later work; T334: the process-shared group's list by the same rule
    for name in ("signals", "timers", "pshared", "sched"):
        entries = _lines(os.path.join(ROOT, "libc", "tests", "c", f"pts.{name}.list"))
        assert entries and len(set(entries)) == len(entries), f"pts.{name}.list is empty or names a directory twice"
        for l in _lines(os.path.join(ROOT, "libc", "tests", "c", f"pts.{name}.skipped")):
            assert len(l.split(None, 1)) == 2, f"a skipped case without its reason: {l}"
            assert not re.search(r"\b(later|deferred|not yet|todo)\b", l, re.I), f"a reason that is \"later\": {l}"
            assert l.split()[0].split("/")[0] in {e.lstrip("?").split("/")[0] for e in entries}, f"a skipped case of a directory that is not listed: {l}"
    # T334: a case whose verdict alone is compared (`pts.c`, `verdict_only`) is a case that runs
    with open(RUNNER) as f:
        names = re.findall(r'"([a-z_0-9]+/[0-9-]+)"', f.read().split("static int verdict_only", 1)[1].split("\n}", 1)[0])
    skip = {l.split()[0] for l in _lines(PSHARED_SKIPPED)}
    assert names and not set(names) & skip, f"a case is both skipped and run by its verdict: {set(names) & skip}"
    assert pshared_c_expected_shape(), "pshared.expected is not a transcript"


def pshared_c_expected_shape():
    want = committed("pshared.expected")
    return want and want[-1] == "pshared: 0 failures" and all(l.startswith("ok: ") for l in want[:-1])


def case_cc_self_test():
    """C from before C23, as some cases are written, compiles as the cases are compiled. The standard must be named: a host whose compiler
    takes an older one by default (an Apple host) would otherwise pass what a Linux host refuses."""
    assert any(a.startswith("-std=") for a in CASE_CC), "the cases are compiled with the host compiler's own C standard"
    old = "static int bool; static void any(); void (*handler)(int) = any; static void any() { bool = 1; }\n"
    cc = subprocess.run(CASE_CC + ["-fsyntax-only", "-x", "c", "-"], input=old, capture_output=True, text=True)
    assert cc.returncode == 0, "C from before C23 does not compile as the cases are compiled: " + cc.stderr[-600:]


def must_print_self_test():
    """A missing, a repeated and a reordered line each show in what `must_print` says."""
    must_print("x.expected", ["a", "b"], ["a", "b"])
    for live, line in ((["a", "c"], "-b"), (["a", "b", "b", "c"], "+b"), (["b", "a", "c"], "+b")):
        try:
            must_print("x.expected", ["a", "b", "c"], live)
        except SystemExit as e:
            assert line in str(e).splitlines(), (live, str(e))
        else:
            raise AssertionError(f"{live} passed for a, b, c")


def self_test():
    host_run_self_test()
    must_print_self_test()
    case_cc_self_test()
    group_self_test()
    assert cases(), "no cases"
    assert len(set(cases())) == len(cases()), "a case twice"
    for n in cases():
        k, _, t = n.partition("/")
        assert k in ("mmap", "munmap", "fork", "pthread_atfork") and t, n
    if fetched():
        for n in cases():
            assert os.path.isfile(os.path.join(SRC, "conformance", "interfaces", n + ".c")), n
        if os.path.exists(PSHARED_EXPECTED):
            # (the group is validated, and so built and run, once its transcript is committed)
            for n in pshared_cases():
                assert os.path.isfile(os.path.join(SRC, "conformance", "interfaces", n + ".c")), n
    # (from here every transcript is compared before any failure is said)
    unmet = []
    for check in (malloc_c_expected, fdthreads_c_expected, files_c_expected, sockets_c_expected, rwlock_c_expected, tls_c_expected, wait_self_test):
        attempt(unmet, check)
    if linux():
        attempt(unmet, pshared_c_expected)
    if not fetched():
        if unmet:
            raise SystemExit("\n".join(unmet))
        print("posix_tests: sources not fetched; list only")
        return
    if linux():
        attempt(unmet, pts_expected)
        attempt(unmet, pts_expected, True)
        attempt(unmet, mmap_expected)
        attempt(unmet, pshared_expected)
    if unmet:
        raise SystemExit("\n".join(unmet))
    t = host_transcript()
    assert t and t[-1].startswith("pts: "), t[-3:]
    bad = [l for l in t if ": exit " in l and not l.endswith((" 0", " 4"))]
    # (the list is what passes on the Linux hosts CI uses; an Apple host differs in a few cases)
    assert not bad or not sys.platform.startswith("linux"), f"the host itself does not pass: {bad}"
    print("posix_tests: self-test ok,", t[-1])


if __name__ == "__main__":
    if "--list" in sys.argv:
        print("\n".join(cases()))
    elif "--self-test" in sys.argv:
        self_test()
    elif "--wait-self-test" in sys.argv:
        wait_self_test()
        print("posix_tests: the waiting programs' transcripts are " + ("this host's" if linux() else "committed (not run: not Linux)"))
    elif "--malloc-c" in sys.argv:
        print("\n".join(host_malloc_c_transcript()))
    elif "--sockets-c" in sys.argv:
        print("\n".join(host_sockets_c_transcript()))
    elif "--eintr-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("eintr")))
    elif "--stdiolock-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("stdiolock")))
    elif "--sigrt-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("sigrt", "run")))
    elif "--sigctx-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("sigctx", "run")))
    elif "--sigasync-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("sigasync", "run")))
    elif "--cancel-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("cancel")))
    elif "--faults-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("faults")))
    elif "--epoll-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("epoll")))
    elif "--udp-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("udp")))
    elif "--pollmany-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("pollmany")))
    elif "--args-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("args", "args")))
    elif "--args-env-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("args", "args", "env")))
    elif "--msgs-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("msgs", "run")))
    elif "--msgs-rcvbuf-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("msgs", "msgs", "rcvbuf")))
    elif "--unix-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("unix", "run", "/tmp")))
    elif "--scm-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("scm", "run", "/tmp")))
    elif "--pipes-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("pipes", "run")))
    elif "--paths-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("paths", "paths")))
    elif "--limits-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("limits")))
    elif "--fdkinds-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("fdkinds")))
    elif "--inherit-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("inherit", "run", "/tmp")))
        print("\n".join(host_wait_c_transcript("inherit", "actions", "/tmp")))
    elif "--prefork-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("prefork", sys.argv[sys.argv.index("--prefork-c") + 1])))
    elif "--shareflags-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("shareflags", "run")))
    elif "--pidfd-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("pidfd", "run")))
    elif "--memfd-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("memfd", "run")))
    elif "--cloexec-c" in sys.argv:
        print("\n".join(host_wait_c_transcript("cloexec", "flags", ".")))
    elif "--rwlock-c" in sys.argv:
        print("\n".join(host_rwlock_c_transcript()))
    elif "--tls-c" in sys.argv:
        print("\n".join(host_tls_c_transcript()))
    elif "--children-c" in sys.argv:
        print("\n".join(host_children_c_transcript()))
    elif "--files-c" in sys.argv:
        print("\n".join(host_files_c_transcript()))
    elif "--locks-c" in sys.argv:
        print("\n".join(host_locks_c_transcript()))
    elif "--fdthreads-c" in sys.argv:
        print("\n".join(host_fdthreads_c_transcript()))
    elif "--pshared-c" in sys.argv:
        print("\n".join(host_pshared_c_transcript()))
    elif "--pshared" in sys.argv or "--pshared-write" in sys.argv:
        if not fetched():
            raise SystemExit("the Open POSIX Test Suite is not fetched (make fetch-third-party)")
        lines = host_transcript(pshared=True)
        if "--pshared-write" in sys.argv:
            with open(PSHARED_EXPECTED, "w") as f:
                f.write("\n".join(lines) + "\n")
            print(f"wrote pts.pshared.expected ({len(lines)} lines): read it, and list in pts.pshared.skipped what the OS cannot pass")
        else:
            print("\n".join(lines))
    else:
        if not fetched():
            raise SystemExit("the Open POSIX Test Suite is not fetched (make fetch-third-party)")
        print("\n".join(host_transcript("--fork" in sys.argv)))
