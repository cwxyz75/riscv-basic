#!/usr/bin/env python3
"""The Open POSIX Test Suite's `mmap` and `munmap` conformance tests (S11-MMAP), as a transcript oracle.

The sources are fetched by `make fetch-third-party` (name `posixtest`, pinned by sha256). `libc/tests/c/pts.list` names the cases that run
(`mmap/1-1` is `conformance/interfaces/mmap/1-1.c`); `libc/tests/c/pts.c` is the runner. This script builds the runner with the host's compiler,
every case with `main` renamed, runs it, and prints the transcript the OS's `ctest pts` must print line for line.

    posix_tests.py            print the host's transcript
    posix_tests.py --fork     print the host's transcript of the `fork` and `pthread_atfork` cases (the suite's `ctest pts fork`)
    posix_tests.py --list     print the cases (one per line)
    posix_tests.py --self-test
"""
import os
import subprocess
import sys
import tempfile

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
SRC = os.path.join(ROOT, "third_party", "fetched", "posixtest", "src", "testcases", "open_posix_testsuite")
LIST = os.path.join(ROOT, "libc", "tests", "c", "pts.list")
RUNNER = os.path.join(ROOT, "libc", "tests", "c", "pts.c")


def cases():
    with open(LIST) as f:
        return [l.strip() for l in f if l.strip() and not l.startswith("#")]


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


def host_transcript(forks=False):
    names = cases()
    with tempfile.TemporaryDirectory() as d:
        files = write_sources(d, names)
        exe = os.path.join(d, "pts_host")
        cmd = ["cc", "-O1", "-w", "-DSTANDALONE", "-I", os.path.join(SRC, "include"), "-o", exe, RUNNER] + files + ["-lpthread"]
        cc = subprocess.run(cmd, capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host oracle: " + cc.stderr[-600:])
        run = subprocess.run([exe, "pts"] + (["fork"] if forks else []), capture_output=True, text=True, timeout=300, cwd=d)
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
        run = subprocess.run([exe, "mmap"], capture_output=True, text=True, timeout=120, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host mmap program exited {run.returncode}: {run.stdout[-300:]}")
        return run.stdout.splitlines()


def committed(name):
    with open(os.path.join(ROOT, "libc", "tests", "c", name)) as f:
        return f.read().splitlines()


def mmap_expected():
    """What `ctest mmap` must print. On a Linux host (CI) the program is built and run there, and must agree with the committed `mmap.expected`
    (so the file cannot go stale); on any other host (an Apple host has other page sizes and other errors) the committed file is the transcript."""
    want = committed("mmap.expected")
    if linux():
        live = host_mmap_transcript()
        if live != want:
            raise SystemExit("mmap.expected is not what the host prints:\n" + "\n".join(l for l in live if l not in want) + "\n(regenerate it from the host's output)")
    return want


def pts_expected(forks=False):
    """The Open POSIX Test Suite transcript `ctest pts` (`ctest pts fork` for the cases of `fork` and `pthread_atfork`, which the suite runs, S11-FORK)
    must print: live from the host on Linux (and then equal to the committed `pts.expected`, or `pts.fork.expected`, which other hosts use: an Apple
    host fails `mmap/5-1` and `mmap/23-1`, whose expectations are Linux's)."""
    name = "pts.fork.expected" if forks else "pts.expected"
    want = committed(name)
    if linux():
        live = host_transcript(forks)
        if live != want:
            raise SystemExit(name + " is not what the host prints:\n" + "\n".join(l for l in live if l not in want))
    return want


def self_test():
    assert cases(), "no cases"
    assert len(set(cases())) == len(cases()), "a case twice"
    for n in cases():
        k, _, t = n.partition("/")
        assert k in ("mmap", "munmap", "fork", "pthread_atfork") and t, n
    if not fetched():
        print("posix_tests: sources not fetched; list only")
        return
    for n in cases():
        assert os.path.isfile(os.path.join(SRC, "conformance", "interfaces", n + ".c")), n
    if linux():
        pts_expected()
        pts_expected(True)
        mmap_expected()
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
    else:
        if not fetched():
            raise SystemExit("the Open POSIX Test Suite is not fetched (make fetch-third-party)")
        print("\n".join(host_transcript("--fork" in sys.argv)))
