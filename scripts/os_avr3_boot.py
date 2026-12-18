#!/usr/bin/env python3
"""AVR3's targeted boot: the suite test `a_long_read_is_a_sequence_of_requests` alone (the kernel-only shard at four harts, `init/ktests.txt` narrowed to it and the
prerequisite `fetch_the_program_image`), on the ordinary kernel (it must pass).

    python3 scripts/os_avr3_boot.py          # one boot, the test alone

A mutation of the test itself (a reader whose binding is not made again after `advance`) is made by hand on `rt::service::Core::bind_read`'s caller in the test (see the
test's comment); the boot must then FAIL, the harness line naming the request that is complete and not bound (READ_REQUEST topic). `init/ktests.txt` is put back
whatever happens. Run by hand (`make os-boot-avr3`): in no tier.
"""
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KTESTS = os.path.join(ROOT, "init", "ktests.txt")
TARGET = "riscv64gc-unknown-none-elf"
PREREQ = "fetch_the_program_image"
TEST = "a_long_read_is_a_sequence_of_requests"


def run(cmd, cwd=ROOT, env=None):
    print("+", " ".join(cmd), flush=True)
    return subprocess.run(cmd, cwd=cwd, env=env).returncode


def main():
    with open(KTESTS) as f:
        full = f.read()
    heads = [l for l in full.splitlines() if l.startswith("#")]
    env = dict(os.environ, OS_SHARD="k", OS_SMP="4")
    try:
        with open(KTESTS, "w") as f:
            f.write("\n".join(heads + [PREREQ, TEST + " slow"]) + "\n")
        if run(["make", "os-user"]) != 0:
            return 1
        if run(["cargo", "build", "--target-dir", "../target/os-avr3"], cwd=os.path.join(ROOT, "kernel")) != 0:
            return 1
        elf = os.path.join(ROOT, "target", "os-avr3", TARGET, "debug", "kernel")
        print("+ boot", elf, flush=True)
        out = subprocess.run([sys.executable, "scripts/os_boot_test.py", elf], cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True).stdout
        for l in out.splitlines():
            if f"##TEST {TEST} " in l or "stalled" in l:
                print(l[:400], flush=True)
        return 0 if f"##TEST {TEST} PASS" in out else 1
    finally:
        with open(KTESTS, "w") as f:
            f.write(full)


if __name__ == "__main__":
    sys.exit(main())
