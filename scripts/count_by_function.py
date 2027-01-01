#!/usr/bin/env python3
"""Kernel instructions per call, by function, inside one counted loop of `instruction_counts_report`; with two kernels, the difference.

    make os-count && cp target/riscv64gc-unknown-none-elf/debug/kernel /tmp/after      # (and the same in the other tree)
    scripts/count_by_function.py channel_call_round_trip /tmp/before /tmp/after

One boot per kernel at one hart under -icount with `kaslr=off`, with the QEMU plugin scripts/count_plugin.c (built here; needs qemu-plugin.h and
glib's headers: set QEMU_PLUGIN_CFLAGS if they are not found). The loop is found by its total: the segment between two `rdinstret` reads of the user
program whose instructions come nearest to the loop's `##BENCH count_<name>` value times its calls (`--calls`, the `n` of the test: 200).
Names are symbols, so inlined code counts for the function it was inlined into."""
import argparse
import bisect
import collections
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)


def build_plugin(out_dir):
    so = os.path.join(out_dir, "count_plugin.so")
    flags = os.environ.get("QEMU_PLUGIN_CFLAGS")
    if flags is None:
        qemu = shutil.which("qemu-system-riscv64") or ""
        inc = os.path.join(os.path.dirname(os.path.dirname(qemu)), "include")
        if shutil.which("pkg-config"):
            glib = subprocess.run(["pkg-config", "--cflags", "glib-2.0"], capture_output=True, text=True).stdout
        else:  # (Homebrew without pkg-config: the headers beside QEMU's)
            glib = f"-I{inc}/glib-2.0 -I{os.path.dirname(inc)}/lib/glib-2.0/include"
        flags = f"-I{inc} {glib}"
    link = ["-bundle", "-undefined", "dynamic_lookup"] if sys.platform == "darwin" else ["-shared", "-fPIC"]
    subprocess.run(["cc", "-O2", *link, "-o", so, os.path.join(HERE, "count_plugin.c"), *shlex.split(flags)], check=True)
    return so


def symbols(kernel):
    nm = shutil.which("llvm-nm") or "/opt/homebrew/opt/llvm/bin/llvm-nm"
    out = subprocess.run([nm, "-n", "--demangle", kernel], capture_output=True, text=True, check=True).stdout
    addrs, names = [], []
    for line in out.splitlines():
        p = line.split(" ", 2)
        if len(p) == 3 and p[0] and p[1] in "tTwW" and not p[2].startswith((".L", "$")):
            addrs.append(int(p[0], 16))
            names.append(re.sub(r"::h[0-9a-f]{16}$| ?\(?\.llvm\.\d+\)?", "", p[2]))
    return addrs, names


def per_call(boot, plugin, kernel, name, calls, out_dir):
    counts = os.path.join(out_dir, "counts")
    if os.path.exists(counts):
        os.remove(counts)
    result = boot.run(kernel, extra=("-plugin", f"{plugin},out={counts}"))
    text = result[3]
    m = re.search(r"##BENCH count_%s (\d+)" % re.escape(name), text)
    if not m or not os.path.exists(counts):
        sys.exit(f"{kernel}: no count_{name} line or no counts (status {result[1]}); is it a kernel of `make os-count`?")
    addrs, names = symbols(kernel)
    segments = collections.defaultdict(collections.Counter)
    with open(counts) as f:
        for line in f:
            seg, va, n = line.split()
            segments[int(seg)][names[bisect.bisect_right(addrs, int(va, 16)) - 1]] += int(n)
    bench = int(m.group(1))
    best = min(segments.values(), key=lambda s: abs(sum(s.values()) - bench * calls))
    kernel_per_call = sum(best.values()) / calls
    if not 0.8 * bench <= kernel_per_call <= 1.02 * bench:
        sys.exit(f"{kernel}: no segment matches count_{name} = {bench} over {calls} calls (nearest {kernel_per_call:.0f}): is --calls right?")
    print(f"{kernel}: the row says {bench}; kernel instructions per call inside the loop {kernel_per_call:.1f}")
    return {f: n / calls for f, n in best.items()}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("name", help="the row without its count_ prefix")
    ap.add_argument("kernel", nargs="+", help="one kernel, or a base and a changed one")
    ap.add_argument("--calls", type=int, default=200)
    ap.add_argument("--top", type=int, default=30)
    args = ap.parse_args()
    os.environ.update(OS_SMP="1", OS_DISK="0", OS_ICOUNT="shift=0,sleep=off", OS_CENSUS="0", OS_BOOT_ARGS="kaslr=off", OS_BENCH_FULL="1")
    os.environ.setdefault("OS_BOOT_STALL", "900")
    sys.path.insert(0, HERE)
    os.chdir(ROOT)
    import os_boot_test as boot  # (reads the environment set above)

    with tempfile.TemporaryDirectory() as d:
        plugin = build_plugin(d)
        runs = [per_call(boot, plugin, k, args.name, args.calls, d) for k in args.kernel[:2]]
    last = runs[-1]
    if len(runs) == 1:
        rows = sorted(last, key=lambda f: -last[f])
        for f in rows[: args.top]:
            print(f"{last[f]:10.1f}  {f}")
    else:
        base = runs[0]
        rows = sorted(set(base) | set(last), key=lambda f: -abs(last.get(f, 0) - base.get(f, 0)))
        for f in rows[: args.top]:
            d_ = last.get(f, 0) - base.get(f, 0)
            if abs(d_) >= 1:
                print(f"{d_:+10.1f}  {base.get(f, 0):9.1f} -> {last.get(f, 0):9.1f}  {f}")


if __name__ == "__main__":
    main()
