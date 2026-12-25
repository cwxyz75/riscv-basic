#!/usr/bin/env python3
"""Launch-rate measurement (AVR4): boot the interactive kernel and time 100 spawns started by xargs (`vfork`, a request to the shell, a launch, a wait each), RUNS times,
each after the same calibration as `s4e_shell_test.py` (a fixed amount of guest work), and print one `spawn_bench: spawns S s calibration C s ratio R` line per run.
Run by hand to compare two kernels: `python3 scripts/spawn_bench.py KERNEL_ELF [RUNS]` (in no tier).
"""
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import s4e_shell_test as t  # noqa: E402


def timed(s, cmd, lines=0):
    """Run `cmd`; read `time`'s three lines and `lines` more, in any order (the count of a pipeline's last stage may come before `time`'s lines)."""
    s.prompt()
    s.p.stdin.write(cmd + b"\n")
    s.p.stdin.flush()
    s.next_line("the echo")
    real = None
    left = 3 + lines
    while left:
        line = s.next_line("the time")
        if line.startswith(b"LNCH"):
            print(line.decode(), flush=True)
            continue
        left -= 1
        m = re.fullmatch(rb"real\t(\d+)m ([\d.]+)s", line)
        if m:
            real = int(m.group(1)) * 60 + float(m.group(2))
    return real


def main():
    runs = int(sys.argv[2]) if len(sys.argv) > 2 else 5
    s = t.Session(sys.argv[1])
    s.skip_to(t.BANNER, "the banner")
    for _ in range(runs):
        cal = timed(s, b"busybox time busybox seq 200000 | busybox wc -l", 1)
        sp = timed(s, b"busybox seq 100 | busybox time busybox xargs -n 1 busybox true")
        print(f"spawn_bench: spawns {sp:.2f} s calibration {cal:.2f} s ratio {sp / cal:.2f}", flush=True)
    s.p.kill()


if __name__ == "__main__":
    main()
