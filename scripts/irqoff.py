#!/usr/bin/env python3
"""How long interrupts stay off, in instructions: boot a `latency-marks` kernel under the plugin `scripts/irqoff_span.c` and list every
interrupts-off stretch above a size, by the place where it ended. For a person's measurement; no gate runs it. How to use it, and what the figures
mean: docs/reference/TEST-TOOLS.md, "Interrupts-off stretches in instructions".

  irqoff.py KERNEL_ELF [--icount] [--over N] [--profile N] [--out DIR] [--report-only]

Needs QEMU with TCG plugins (its header `qemu-plugin.h`; `QEMU_PLUGIN_INCLUDE` if it is not beside QEMU), a C compiler and glib. The boot is `os_boot_test.py`'s, so `OS_SMP`, `OS_BOOT_TIMEOUT`
and its other settings apply.
"""
import argparse
import bisect
import collections
import os
import re
import shutil
import struct
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)


def build_plugin(out):
    so = os.path.join(out, "irqoff_span.so")
    src = os.path.join(HERE, "irqoff_span.c")
    if os.path.exists(so) and os.path.getmtime(so) >= os.path.getmtime(src):
        return so
    qemu = shutil.which("qemu-system-riscv64") or sys.exit("irqoff: no qemu-system-riscv64 on PATH")
    include = os.environ.get("QEMU_PLUGIN_INCLUDE") or os.path.join(os.path.dirname(os.path.dirname(qemu)), "include")
    if shutil.which("pkg-config"):
        glib = subprocess.check_output(["pkg-config", "--cflags", "--libs", "glib-2.0"], text=True).split()
    else:  # Homebrew without pkg-config
        g = subprocess.check_output(["brew", "--prefix", "glib"], text=True).strip()
        glib = [f"-I{g}/include/glib-2.0", f"-I{g}/lib/glib-2.0/include", f"-L{g}/lib", "-lglib-2.0"]
    loose = ["-undefined", "dynamic_lookup"] if sys.platform == "darwin" else []
    subprocess.check_call([os.environ.get("CC", "cc"), "-O2", "-shared", "-fPIC", *loose, "-I" + include, src, "-o", so, *glib])
    return so


class Elf:
    """What the report needs of the kernel's file: its loaded bytes, its relative relocations and its function symbols."""

    def __init__(self, path):
        d = self.data = open(path, "rb").read()
        shoff, = struct.unpack_from("<Q", d, 0x28)
        entsize, count = struct.unpack_from("<HH", d, 0x3A)
        sections = [struct.unpack_from("<IIQQQQIIQQ", d, shoff + i * entsize) for i in range(count)]
        self.loaded = [(s[3], s[5], s[4]) for s in sections if s[2] & 2 and s[1] != 8]
        self.relative = {}
        self.functions = []
        for s in sections:
            if s[1] == 4:  # RELA
                for o in range(s[4], s[4] + s[5], 24):
                    where, info, addend = struct.unpack_from("<QQq", d, o)
                    if info & 0xFFFFFFFF == 3:
                        self.relative[where] = addend & (2**64 - 1)
            if s[1] == 2:  # SYMTAB
                names = sections[s[6]][4]
                for o in range(s[4], s[4] + s[5], 24):
                    name, info, _, _, value, size = struct.unpack_from("<IBBHQQ", d, o)
                    if info & 15 == 2:
                        self.functions.append((value, size, d[names + name:d.index(b"\0", names + name)].decode()))
        self.functions.sort()

    def read(self, address, n):
        for va, size, offset in self.loaded:
            if va <= address and address + n <= va + size:
                return self.data[offset + address - va:offset + address - va + n]
        return None

    def location(self, address, slide):
        """The `core::panic::Location` at run address `address`: `file:line`, or None."""
        va = (address - slide) & (2**64 - 1)
        raw = self.read(va, 24)
        if raw is None:
            return None
        pointer, n, line, _ = struct.unpack("<QQII", raw)
        pointer = self.relative.get(va, (pointer - slide) & (2**64 - 1))
        name = self.read(pointer, n) if 3 < n < 200 and 0 < line < 100000 else None
        if name is None or not name.endswith(b".rs"):
            return None
        return name.decode().replace("kernel/src/", "") + ":" + str(line)

    def slide(self, sites):
        """The kernel's load offset (KASLR): the page-aligned one at which the most end sites read as locations."""
        high = [(va, size) for va, size, _ in self.loaded if va >> 63]
        base, top = min(va for va, _ in high), max(va + size for va, size in high)
        sample = sorted(sites)[:64]
        best = (0, 0)
        slide = (min(sample) - top) & ~0xFFF
        while slide <= min(sample) - base:
            found = sum(1 for s in sample if self.location(s, slide))
            if found > best[0]:
                best = (found, slide)
            if found == len(sample):
                break
            slide += 0x1000
        return best[1]

    def function(self, va):
        i = bisect.bisect(self.functions, (va, 2**64, "")) - 1
        if i < 0:
            return hex(va)
        name, parts, j = self.functions[i][2], [], 0
        for m in re.finditer(r"\d+", name):
            start, n = m.end(), int(m.group())
            if start < j:
                continue
            word = name[start:start + n].lstrip("_")
            if len(word) > 1 and len(name[start:start + n]) == n and re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", word):
                parts.append(word)
                j = start + n
        return "::".join(parts[-3:]) or name


def call_names():
    """System call numbers to names, from the table in `abi` (a kernel built with `ABI_SHUFFLE_SEED` numbers them otherwise: no names then)."""
    if os.environ.get("ABI_SHUFFLE_SEED"):
        return {}
    abi = open(os.path.join(HERE, "..", "abi", "src", "lib.rs")).read()
    table = abi[abi.index("    syscalls! {\n"):]
    table = table[:table.index("\n    }\n")]
    return {int(n): name.lower() for name, n in re.findall(r"^\s+([A-Z][A-Z0-9_]*) = (\d+),", table, re.M)}


def report(spans, kernel, over):
    stretches, sites = [], []
    for line in open(spans):
        w = line.split()
        if w and w[0] in ("L", "S"):
            row = dict(zip(w[1::2], w[2::2]))
            row["site"] = int(row["site"], 16)
            (stretches if w[0] == "L" else sites).append(row)
        elif w and w[0] == "H" and stretches:
            stretches[-1]["blocks"] = [(int(w[i], 16), int(w[i + 1])) for i in range(1, len(w), 2)]
    if not sites and not stretches:
        sys.exit("irqoff: the plugin saw no marked stretch (is the kernel built with --features latency-marks?)")
    elf = Elf(kernel)
    slide = elf.slide(list({x["site"] for x in sites or stretches}))  # (a boot that was killed wrote no `S` lines)
    name = lambda a: elf.location(a, slide) or hex(a)
    calls = call_names()
    big = collections.defaultdict(list)
    for x in stretches:
        if int(x["insns"]) + int(x["firmware"]) > over:
            call = calls.get(int(x.get("call", -1)))
            big[name(x["site"]) + (" in " + call if call else "")].append(x)
    print(f"stretches ended at {len(sites)} sites; over {over} instructions of the kernel and the firmware, by end site (number, largest, median; firmware of the largest):")
    for site, rows in sorted(big.items(), key=lambda kv: -max(int(r["insns"]) for r in kv[1])):
        sizes = sorted(int(r["insns"]) + int(r["firmware"]) for r in rows)
        top = max(rows, key=lambda r: int(r["insns"]) + int(r["firmware"]))
        print(f"  {sizes[-1]:>9} {sizes[len(sizes) // 2]:>9} x{len(sizes):<6} {site}  (firmware {top['firmware']})")
        if "blocks" in top:
            by = collections.Counter()
            for pc, n in top["blocks"]:
                by[elf.function(pc - slide)] += n
            for function, n in by.most_common(14):
                print(f"               {n:>9} {function}")
    print("every end site's largest stretch, the twenty largest:")
    for s in sorted(sites, key=lambda s: -int(s["max_insns"]))[:20]:
        print(f"  {s['max_insns']:>9} x{s['n']:<8} {name(s['site'])}")


def main():
    a = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    a.add_argument("kernel")
    a.add_argument("--icount", action="store_true", help="1 instruction = 1 ns of guest time (one hart; no disks)")
    a.add_argument("--over", type=int, default=100000)
    a.add_argument("--profile", type=int, default=0, help="attribute the instructions of stretches over N to functions (slow)")
    a.add_argument("--out", default=os.path.join(HERE, "..", "target", "irqoff"))
    a.add_argument("--report-only", action="store_true")
    args = a.parse_args()
    out = os.path.abspath(args.out)
    os.makedirs(out, exist_ok=True)
    spans, log = os.path.join(out, "spans"), os.path.join(out, "boot.log")
    status, timed_out = 0, False
    if not args.report_only:
        import os_boot_test

        plugin = f"{build_plugin(out)},out={spans},over={args.over},profile={args.profile}"
        extra = ["-plugin", plugin] + (["-icount", "shift=0,sleep=off"] if args.icount else [])
        _, status, timed_out, text = os_boot_test.run(args.kernel, extra=extra)
        open(log, "w").write(text)
        print(f"boot: exit status {status}, timed out {timed_out}; serial output in {log}")
    report(spans, args.kernel, args.over)
    sys.exit(1 if status or timed_out else 0)


if __name__ == "__main__":
    main()
