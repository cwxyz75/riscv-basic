#!/usr/bin/env python3
"""The Open POSIX Test Suite's `mmap` and `munmap` conformance tests (S11-MMAP), as a transcript oracle.

The sources are fetched by `make fetch-third-party` (name `posixtest`, pinned by sha256). `libc/tests/c/pts.list` names the cases that run
(`mmap/1-1` is `conformance/interfaces/mmap/1-1.c`); `libc/tests/c/pts.c` is the runner. This script builds the runner with the host's compiler,
every case with `main` renamed, runs it, and prints the transcript the OS's `ctest pts` must print line for line.

    posix_tests.py            print the host's transcript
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
            f.write(f'#define main pts_main_{i}\n#include "{path}"\n#undef main\n')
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


def host_transcript():
    names = cases()
    with tempfile.TemporaryDirectory() as d:
        files = write_sources(d, names)
        exe = os.path.join(d, "pts_host")
        cmd = ["cc", "-O1", "-w", "-DSTANDALONE", "-I", os.path.join(SRC, "include"), "-o", exe, RUNNER] + files + ["-lpthread"]
        cc = subprocess.run(cmd, capture_output=True, text=True)
        if cc.returncode != 0:
            raise SystemExit("could not build the host oracle: " + cc.stderr[-600:])
        run = subprocess.run([exe, "pts"], capture_output=True, text=True, timeout=300, cwd=d)
        if run.returncode != 0:
            raise SystemExit(f"the host oracle exited {run.returncode}: {run.stdout[-300:]}")
        return run.stdout.splitlines()


def self_test():
    assert cases(), "no cases"
    assert len(set(cases())) == len(cases()), "a case twice"
    for n in cases():
        k, _, t = n.partition("/")
        assert k in ("mmap", "munmap") and t, n
    if not fetched():
        print("posix_tests: sources not fetched; list only")
        return
    for n in cases():
        assert os.path.isfile(os.path.join(SRC, "conformance", "interfaces", n + ".c")), n
    t = host_transcript()
    assert t and t[-1].startswith("pts: "), t[-3:]
    print("posix_tests: self-test ok,", t[-1])


if __name__ == "__main__":
    if "--list" in sys.argv:
        print("\n".join(cases()))
    elif "--self-test" in sys.argv:
        self_test()
    else:
        if not fetched():
            raise SystemExit("the Open POSIX Test Suite is not fetched (make fetch-third-party)")
        print("\n".join(host_transcript()))
