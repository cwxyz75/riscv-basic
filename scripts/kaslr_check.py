#!/usr/bin/env python3
"""HD3 acceptance (KERNEL-V1-SPEC 7.3): ten boots of the kernel give at least six distinct slides of the image and at least four distinct direct-map
and four stack-window bases (OD293), and `kaslr=off` gives one of each. Each boot is stopped as soon as the kernel has printed its `kaslr:` line (a few seconds). Usage: kaslr_check.py KERNEL_ELF."""
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import host_cores  # noqa: E402  (OD183: no more harts in flight than the host has cores)

MACHINE = "virt,aia=aplic-imsic,iommu-sys=on"
LINE = re.compile(r"kaslr: image slid (0x[0-9a-f]+) bytes, direct map at (0x[0-9a-f]+)")
WINDOW = re.compile(r"kaslr: stack window at (0x[0-9a-f]+), (\d+) slots")


def boot(kernel, args=""):
    cmd = ["qemu-system-riscv64", "-machine", MACHINE, "-bios", "default", "-m", "256M", "-display", "none", "-serial", "stdio", "-monitor", "none",
           "-cpu", "rva23s64", "-append", f"shard=k ram=256M {args}", "-kernel", kernel]
    p = host_cores.spawn(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
    first = None
    try:
        for line in p.stdout:
            m = LINE.search(line)
            if m:
                first = int(m.group(1), 16), int(m.group(2), 16)
            m = WINDOW.search(line)
            if m and first:
                return first + (int(m.group(1), 16),)
    finally:
        p.kill()
        p.wait()
    sys.exit("the kernel never printed its kaslr line")


def main():
    kernel = sys.argv[1]
    runs = [boot(kernel) for _ in range(10)]
    slides, bases, windows = {r[0] for r in runs}, {r[1] for r in runs}, {r[2] for r in runs}
    print(f"kaslr: ten boots, {len(slides)} distinct slides, {len(bases)} distinct direct-map bases, {len(windows)} distinct stack-window bases")
    if len(slides) < 6 or len(bases) < 4 or len(windows) < 4:
        sys.exit("kaslr_check: too little variation (want at least 6 slides, 4 direct-map bases and 4 stack-window bases)")
    # (OD293: the stack window is placed on a whole GiB of its 64 GiB region, 0xffffffe000000000 to 0xfffffff000000000)
    if any(w % (1 << 30) or not 0xFFFFFFE000000000 <= w < 0xFFFFFFF000000000 for w in windows):
        sys.exit(f"kaslr_check: a stack window outside its region: {sorted(map(hex, windows))}")
    off = {boot(kernel, "kaslr=off") for _ in range(3)}
    if off != {(0, 0xFFFFFFC000000000, 0xFFFFFFE000000000)}:
        sys.exit(f"kaslr_check: kaslr=off gave {off}, not one unslid layout")
    print("kaslr: kaslr=off gives the unslid layout")


main()
