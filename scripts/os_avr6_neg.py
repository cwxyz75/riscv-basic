#!/usr/bin/env python3
"""AVR6's negative controls on the boot: each fault feature of the kernel is built, and the one suite test that guards its mechanism is booted alone
(the kernel-only shard at four harts, `init/ktests.txt` narrowed to the test and the swap prerequisite `fetch_the_program_image`) and must FAIL.

    python3 scripts/os_avr6_neg.py              # the three, one boot at a time
    python3 scripts/os_avr6_neg.py swap-keep-s5  # one

`init/ktests.txt` is put back whatever happens (the file is read by the suite's build, so the narrowed list is the one built in; the next ordinary
build rebuilds the suite). One boot at a time: each runs a machine of its own. Run by hand (`make os-boot-neg-avr6`): it is in no tier.
"""
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KTESTS = os.path.join(ROOT, "init", "ktests.txt")
TARGET = "riscv64gc-unknown-none-elf"
PREREQ = "fetch_the_program_image"

# (name, cargo feature, the test that must fail without the mechanism)
CONTROLS = [
    ("flush-own-only", "fault-swap-flush-own-only", "a_swap_read_waits_for_a_frame_a_write_frees"),
    ("keep-s5", "fault-swap-keep-s5", "a_swap_read_with_no_frame_and_nothing_in_flight_is_no_memory"),
    ("keep-s5-b", "fault-swap-keep-s5", "a_flush_that_is_no_threads_ends_a_starved_read_with_nothing_in_flight_no_memory"),
    ("count-first", "fault-starved-count-first", "a_starved_entry_marks_before_it_counts"),
]


def run(cmd, cwd=ROOT, env=None):
    print("+", " ".join(cmd), flush=True)
    return subprocess.run(cmd, cwd=cwd, env=env).returncode


def main():
    want = set(sys.argv[1:])
    chosen = [c for c in CONTROLS if not want or c[0] in want]
    if not chosen:
        print("no such control; known: " + ", ".join(c[0] for c in CONTROLS), file=sys.stderr)
        return 2
    with open(KTESTS) as f:
        full = f.read()
    heads = [l for l in full.splitlines() if l.startswith("#")]
    failed = []
    try:
        for name, feature, test in chosen:
            with open(KTESTS, "w") as f:
                f.write("\n".join(heads + [PREREQ, test + " slow"]) + "\n")
            if run(["make", "os-user"]) != 0:
                return 1
            tdir = f"../target/os-avr6-{name}"
            if run(["cargo", "build", "--features", feature, "--target-dir", tdir], cwd=os.path.join(ROOT, "kernel")) != 0:
                return 1
            elf = os.path.join(ROOT, "target", f"os-avr6-{name}", TARGET, "debug", "kernel")
            env = dict(os.environ, OS_SHARD="k", OS_SMP="4")
            if run([sys.executable, "scripts/os_boot_test.py", "--neg", elf, test], env=env) != 0:
                failed.append(name)
    finally:
        with open(KTESTS, "w") as f:
            f.write(full)
    if failed:
        print("negative controls that did not catch their fault: " + ", ".join(failed), file=sys.stderr)
        return 1
    print("every negative control caught its fault: " + ", ".join(c[0] for c in chosen))
    return 0


if __name__ == "__main__":
    sys.exit(main())
