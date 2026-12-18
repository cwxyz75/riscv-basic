#!/usr/bin/env python3
"""AVR4 and AVR5's targeted boot: the suite tests named on the command line alone (the kernel-only shard at four harts, `init/ktests.txt` narrowed to them), on the
kernel as it is: the boot passes when every test passes.

    python3 scripts/os_avr45_boot.py a_stalled_strings_pager_ends_with_its_client ...

A mutation (the launcher naming job 0 in its requests, the launcher not dropping a start on GONE, the shell charging its own job, a dropped `PendingSpawn`'s reader kept alive)
is made by hand in the source, and the boot must then FAIL in the test that guards it (TEST-TOOLS). `init/ktests.txt` is put back whatever happens. Run by hand
(`make os-boot-avr45 TESTS="..."`): in no tier.
"""
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KTESTS = os.path.join(ROOT, "init", "ktests.txt")
TARGET = "riscv64gc-unknown-none-elf"
TESTS = sys.argv[1:]


def run(cmd, cwd=ROOT, env=None):
    print("+", " ".join(cmd), flush=True)
    return subprocess.run(cmd, cwd=cwd, env=env).returncode


def main():
    if not TESTS:
        print(__doc__)
        return 2
    with open(KTESTS) as f:
        full = f.read()
    heads = [l for l in full.splitlines() if l.startswith("#")]
    env = dict(os.environ, OS_SHARD="k", OS_SMP="4")
    try:
        with open(KTESTS, "w") as f:
            f.write("\n".join(heads + [t + " slow" for t in TESTS]) + "\n")
        if run(["make", "os-user"]) != 0:
            return 1
        if run(["cargo", "build", "--target-dir", "../target/os-avr45"], cwd=os.path.join(ROOT, "kernel")) != 0:
            return 1
        elf = os.path.join(ROOT, "target", "os-avr45", TARGET, "debug", "kernel")
        print("+ boot", elf, flush=True)
        out = subprocess.run([sys.executable, "scripts/os_boot_test.py", elf], cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True).stdout
        for l in out.splitlines():
            if any(f"##TEST {t} " in l for t in TESTS):
                print(l[:400], flush=True)
        return 0 if all(f"##TEST {t} PASS" in out for t in TESTS) else 1
    finally:
        with open(KTESTS, "w") as f:
            f.write(full)


if __name__ == "__main__":
    sys.exit(main())
