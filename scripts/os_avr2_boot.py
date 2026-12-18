#!/usr/bin/env python3
"""AVR2's targeted boots: the read requests' suite tests alone (the kernel-only shard at four harts, `init/ktests.txt` narrowed to the tests and the prerequisite
`fetch_the_program_image`), on the ordinary kernel (they must pass) or on a kernel built with one of the negative controls (the test that guards its mechanism
must FAIL).

    python3 scripts/os_avr2_boot.py pos              # the tests, on the ordinary kernel
    python3 scripts/os_avr2_boot.py rel              # the tests on the release-suite kernel (`os-ktest-release-content`'s), three boots one after the other
    python3 scripts/os_avr2_boot.py no-step          # one control, and so on; no argument: every control, one boot at a time

`init/ktests.txt` is put back whatever happens. Run by hand (`make os-boot-avr2 ARGS=...`): in no tier. (The word's three loom controls, `fault-aread-complete-closed`,
`-register-closed` and `-free-stepping`, are the models' (`kcore/tests/aread_loom.rs`).)
"""
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KTESTS = os.path.join(ROOT, "init", "ktests.txt")
TARGET = "riscv64gc-unknown-none-elf"
PREREQ = "fetch_the_program_image"

TESTS = [
    "vmo_read_async_and_result_check_their_arguments",
    "a_read_request_reads_every_backing",
    "a_stalled_pager_holds_only_its_request",
    "closing_a_read_request_frees_it",
    "a_callers_death_cancels_its_requests",
    "a_read_request_ends_with_its_pager",
    "a_read_request_ends_with_a_failed_page",
    "a_read_request_ends_with_a_shrunk_vmo",
    "a_read_request_ends_with_a_destroyed_vmo",
    "a_read_request_ends_when_a_mapping_drops_the_last_reference",
    "a_read_request_ends_when_a_childs_close_frees_its_pager_parent",
    "read_requests_are_bounded_by_quota_alone",
    "a_read_request_reads_swapped_pages_with_no_thread_waiting",
    "a_read_request_with_no_frame_and_nothing_in_flight_ends_no_memory",
]

SWAPPED = "a_read_request_reads_swapped_pages_with_no_thread_waiting"

# The existing swap test that shares the machine state the two swap tests need (it runs first in `pos`: a read request must leave the swap path as it found it)
NEIGHBOUR = ["a_swap_read_waits_for_its_window_page"]

# (name, cargo feature, the tests that must fail without the mechanism)
CONTROLS = [
    ("no-step", "fault-aread-no-step", TESTS[1:2] + [SWAPPED]),
    ("no-credit", "fault-aread-no-credit", TESTS[2:3]),
    ("no-raise", "fault-aread-no-raise", TESTS[1:2]),
    ("no-unlink", "fault-aread-no-unlink", TESTS[3:4]),
    ("no-gone-note", "fault-aread-no-gone-note", TESTS[9:10]),
]
# The controls whose fault is a panic of the kernel's own check, not a FAIL line of the test (a node freed while linked is `WaitNode::drop`'s assertion):
# the boot must end on that panic (`--expect-panic`).
PANICS = {"no-unlink": "a pager waiter's node was freed while linked"}


def run(cmd, cwd=ROOT, env=None):
    print("+", " ".join(cmd), flush=True)
    return subprocess.run(cmd, cwd=cwd, env=env).returncode


def passed(cmd, env, names):
    """Run a narrowed boot and say whether every test in `names` printed its PASS line (the harness's own exit status also names the kernel tests that the narrowed list left out, which are no failure of these)."""
    print("+", " ".join(cmd), flush=True)
    out = subprocess.run(cmd, cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True).stdout
    bad = [n for n in names if f"##TEST {n} PASS" not in out]
    for n in bad:
        print(f"NOT PASSED: {n}", flush=True)
        print("\n".join(l[:400] for l in out.splitlines() if f"##TEST {n} " in l), flush=True)
    return not bad


def narrow(heads, names):
    with open(KTESTS, "w") as f:
        f.write("\n".join(heads + [PREREQ] + [n + " slow" for n in names]) + "\n")


def main():
    want = sys.argv[1:]
    with open(KTESTS) as f:
        full = f.read()
    heads = [l for l in full.splitlines() if l.startswith("#")]
    failed = []
    env = dict(os.environ, OS_SHARD="k", OS_SMP="4")
    try:
        if want == ["pos"]:
            narrow(heads, NEIGHBOUR + TESTS)
            if run(["make", "os-user"]) != 0 or run(["cargo", "build", "--target-dir", "../target/os-avr2-pos"], cwd=os.path.join(ROOT, "kernel")) != 0:
                return 1
            elf = os.path.join(ROOT, "target", "os-avr2-pos", TARGET, "debug", "kernel")
            return 0 if passed([sys.executable, "scripts/os_boot_test.py", elf], env, NEIGHBOUR + TESTS) else 1
        if want in (["rel"], ["rel1"]):
            narrow(heads, TESTS if want == ["rel"] else [SWAPPED])
            if run(["make", "os-user"]) != 0:
                return 1
            if run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "init")) != 0:
                return 1
            renv = dict(os.environ, OS_USER_PROFILE="release")
            if run(["cargo", "build", "--release", "--no-default-features", "--features", "release-suite,test-knobs", "--target-dir", "../target/os-avr2-rel"],
                   cwd=os.path.join(ROOT, "kernel"), env=renv) != 0:
                return 1
            elf = os.path.join(ROOT, "target", "os-avr2-rel", TARGET, "release", "kernel")
            for i in range(3 if want == ["rel"] else 1):
                print(f"release-suite boot {i + 1} of 3", flush=True)
                if not passed([sys.executable, "scripts/os_boot_test.py", elf], dict(env, OS_RELEASE_SUITE="1"), TESTS if want == ["rel"] else [SWAPPED]):
                    return 1
            return 0
        for name, feature, tests in [c for c in CONTROLS if not want or c[0] in want]:
            narrow(heads, tests)
            if run(["make", "os-user"]) != 0:
                return 1
            if run(["cargo", "build", "--features", feature, "--target-dir", f"../target/os-avr2-{name}"], cwd=os.path.join(ROOT, "kernel")) != 0:
                return 1
            elf = os.path.join(ROOT, "target", f"os-avr2-{name}", TARGET, "debug", "kernel")
            for t in tests:
                cmd = [sys.executable, "scripts/os_boot_test.py", "--expect-panic", PANICS[name], elf] if name in PANICS else [sys.executable, "scripts/os_boot_test.py", "--neg", elf, t]
                if run(cmd, env=env) != 0:
                    failed.append(f"{name}:{t}")
    finally:
        with open(KTESTS, "w") as f:
            f.write(full)
    if failed:
        print("negative controls that did not catch their fault: " + ", ".join(failed), file=sys.stderr)
        return 1
    print("every negative control caught its fault")
    return 0


if __name__ == "__main__":
    sys.exit(main())
