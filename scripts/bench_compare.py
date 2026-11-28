#!/usr/bin/env python3
"""Compare a benchmark run with the checked-in baseline (SCHED-SMP-SPEC 6.1, slice B).

    bench_compare.py RUN.tsv [BASELINE.tsv] [--max-ratio R]   exit 1 if any benchmark is more than R times slower
    bench_compare.py --self-test                               check that a 3x slowdown is caught
    ... --scaling-floor FILE                                   also fail if a pair_scaling ratio is below its floor in FILE (a TSV of
                                                               `label <TAB> series <TAB> N <TAB> ref_label <TAB> ref_N <TAB> floor`: the cost
                                                               at ref_N pairs on the ref_label boot over the cost at N on the label boot, e.g.
                                                               `smp4 pair_scaling_futex 4 smp1 4 1.0`)
    ... --prefix count_                                        only the rows whose name starts so (the instruction counts of KT5)
    bench_compare.py --provenance                              print the `#@` lines naming this machine and its QEMU (a run file starts with them)

A TSV row is `label <TAB> name <TAB> value <TAB> unit` (the label is the hart count, `smp1`, `smp4`). Every
benchmark reports a *cost* (ns per operation): smaller is better, so a ratio above R is a slowdown. A name in
the run but not in the baseline is reported and not an error (a new benchmark); one in the baseline but not in
the run is an error (a benchmark that stopped running). The threshold is generous (QEMU on a shared host is
noisy, SCHED-SMP-SPEC T75): it catches a 3x slowdown, not a 10% one; compare the printed ratios for those.

The numbers belong to a machine and an emulator (T195: a laptop's wall times against another laptop's baseline were 1.2 to 3.0 times
off, and one build's instruction counts under another QEMU 70% above `bench/counts.tsv`). So a file names where it was measured, in
`#@ machine: ...` and `#@ qemu: ...` lines (`--provenance` prints them; the make targets start every run file with them, and a baseline
recorded from a run file keeps them), and the comparison says so when the run and the baseline differ, or when the baseline names
neither: the ratios then compare two machines, not two builds.
"""
import sys


def load(path, prefix=""):
    rows = {}
    for line in open(path):
        line = line.rstrip("\n")
        if not line or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) != 4 or not parts[2].isdigit():
            raise SystemExit(f"{path}: malformed row {line!r}")
        if parts[1].startswith(prefix):
            rows[(parts[0], parts[1])] = (int(parts[2]), parts[3])
    return rows


def provenance():
    """{"machine": ..., "qemu": ...} of this host: the OS, the architecture and the CPU model, and the first line of the QEMU on the PATH."""
    import platform
    import subprocess
    cpu, arch = "", platform.machine()
    try:
        if platform.system() == "Darwin":
            cpu = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip()
            # (a Python running under Rosetta reports x86_64 on an Apple processor: the machine's own architecture is what counts)
            if subprocess.run(["sysctl", "-n", "hw.optional.arm64"], capture_output=True, text=True).stdout.strip() == "1":
                arch = "arm64"
        else:
            for line in open("/proc/cpuinfo"):
                if line.lower().startswith(("model name", "uarch", "isa")):
                    cpu = line.split(":", 1)[1].strip()
                    break
    except OSError:
        pass
    try:
        qemu = subprocess.run(["qemu-system-riscv64", "--version"], capture_output=True, text=True).stdout.splitlines()[0]
        qemu = qemu.replace("QEMU emulator version ", "", 1).strip()
    except (OSError, IndexError):
        qemu = "none on the PATH"
    return {"machine": " ".join(x for x in (platform.system(), arch, cpu) if x), "qemu": qemu}


def load_provenance(path):
    """The `#@ key: value` lines of a TSV, as a dict ({} when it names none)."""
    out = {}
    for line in open(path):
        if line.startswith("#@ ") and ":" in line:
            k, v = line[3:].split(":", 1)
            out[k.strip()] = v.strip()
    return out


def provenance_note(run_prov, base_prov):
    """What to say about where the run and the baseline were measured: None when they agree."""
    if not base_prov.get("machine") or not base_prov.get("qemu"):
        return ("note: the baseline does not say which machine and QEMU it was measured on, so its numbers may be another machine's: "
                f"this run is {run_prov.get('machine', '?')}, QEMU {run_prov.get('qemu', '?')}")
    differ = [k for k in ("machine", "qemu") if run_prov.get(k) != base_prov.get(k)]
    if not differ:
        return None
    return ("note: the run and the baseline were measured on different "
            + " and ".join("machines" if k == "machine" else "QEMU versions" for k in differ)
            + f" (baseline: {base_prov['machine']}, QEMU {base_prov['qemu']}; this run: {run_prov.get('machine', '?')}, QEMU "
            + f"{run_prov.get('qemu', '?')}): the ratios compare two machines, not two builds")


def compare(run, base, max_ratio):
    problems = []
    for key, (bv, unit) in sorted(base.items()):
        if key not in run:
            problems.append(f"{key[0]} {key[1]}: in the baseline but not in this run")
            continue
        v, u = run[key]
        if u != unit:
            problems.append(f"{key[0]} {key[1]}: unit {u} (baseline {unit})")
            continue
        ratio = v / bv if bv else float("inf")
        flag = "  <-- SLOWER" if ratio > max_ratio else ("  <-- FASTER: record the new value in the baseline" if ratio < 1 / max_ratio else "")
        print(f"{key[0]:6} {key[1]:28} {v:>12} {unit:8} baseline {bv:>12}  x{ratio:5.2f}{flag}")
        if ratio > max_ratio:
            problems.append(f"{key[0]} {key[1]}: {v} {unit} is x{ratio:.2f} the baseline {bv}")
    for key in sorted(set(run) - set(base)):
        print(f"{key[0]:6} {key[1]:28} {run[key][0]:>12} {run[key][1]:8} (new: not in the baseline)")
    return problems


def scaling(run):
    """Print the scaling of every `pair_scaling_<kind>_n<N>` series (SCHED-SMP-SPEC 5.2): the cost at N = 1 over the cost at N,
    which is how many times more round trips a second N pairs complete. Returns {(label, kind, N): ratio}."""
    ratios = {}
    for (label, name), (v, _) in sorted(run.items()):
        kind, _, n = name.rpartition("_n")
        if not kind.startswith("pair_scaling_") or not n.isdigit():
            continue
        one = run.get((label, f"{kind}_n1"))
        if one and v:
            ratios[(label, kind, int(n))] = one[0] / v
            print(f"{label:6} {name:28} scaling x{one[0] / v:5.2f} over one pair")
    return ratios


def check_floors(run, path, seen=None):
    """T252: each recorded floor is a tripwire for the scaling collapsing, not the design's goal (3.0 futex, 2.5 channel_call, not gates:
    SCHED-SMP-SPEC amendment of 2026-11-24). A row compares two figures of the same run file: the cost per round trip at `ref_N` pairs on
    the `ref_label` boot over the cost at `N` pairs on the `label` boot, which is how many times more round trips the second gets through.
    The reference has to be a figure that blocks on every round trip (`bench/scaling.tsv` says why the four-hart one pair does not).
    A floor whose series (or reference) was not run is an error. `seen`, a list, gets the name of every row evaluated (the self-test's)."""
    problems = []
    for line in open(path):
        line = line.rstrip("\n")
        if not line or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) != 6 or not parts[2].isdigit() or not parts[4].isdigit():
            raise SystemExit(f"{path}: malformed row {line!r} (label, series, N, ref_label, ref_N, floor)")
        try:
            floor = float(parts[5])
        except ValueError:
            raise SystemExit(f"{path}: malformed row {line!r} (the floor is not a number)")
        label, kind, n, ref_label, ref_n = parts[0], parts[1], int(parts[2]), parts[3], int(parts[4])
        what = f"{label} {kind} n{n} over {ref_label} n{ref_n}"
        if seen is not None:
            seen.append(what)
        got, ref = run.get((label, f"{kind}_n{n}")), run.get((ref_label, f"{kind}_n{ref_n}"))
        if got is None or ref is None:
            missing = f"{label} {kind}_n{n}" if got is None else f"{ref_label} {kind}_n{ref_n}"
            problems.append(f"{what}: a scaling floor is recorded but {missing} did not run")
            continue
        if not got[0]:
            problems.append(f"{what}: {label} {kind}_n{n} is 0 ns, which is not a measurement")
            continue
        ratio = ref[0] / got[0]
        if ratio < floor:
            problems.append(f"{what}: scaling x{ratio:.2f} is below the floor x{floor:.2f}")
        else:
            print(f"{what:52} scaling x{ratio:5.2f} (floor x{floor:.2f})")
    return problems


def self_test():
    base = {("smp1", "thread_create_join"): (1000, "ns"), ("smp4", "wake_latency_event"): (500, "ns")}
    same = dict(base)
    ok = compare(same, base, 3.0)
    slow = {k: (v * 3 + 1, u) for k, (v, u) in base.items()}
    bad = compare(slow, base, 3.0)
    missing = compare({}, base, 3.0)
    assert not ok, ok
    assert len(bad) == 2, bad
    assert len(missing) == 2, missing
    r = scaling({("smp4", "pair_scaling_futex_n1"): (900, "ns"), ("smp4", "pair_scaling_futex_n4"): (300, "ns")})
    assert r == {("smp4", "pair_scaling_futex", 1): 1.0, ("smp4", "pair_scaling_futex", 4): 3.0}, r
    import os
    import tempfile

    with tempfile.NamedTemporaryFile("w", suffix=".tsv", delete=False) as f:
        f.write("# floors\nsmp4\tpair_scaling_futex\t4\tsmp1\t1\t0.25\nsmp4\tpair_scaling_futex\t2\tsmp4\t1\t0.5\n")
    try:
        one = {("smp1", "pair_scaling_futex_n1"): (40_000, "ns")}
        ok = {**one, ("smp4", "pair_scaling_futex_n4"): (160_000, "ns"), ("smp4", "pair_scaling_futex_n2"): (100_000, "ns"),
              ("smp4", "pair_scaling_futex_n1"): (60_000, "ns")}
        assert check_floors(ok, f.name) == [], check_floors(ok, f.name)
        # each row has its own reference: a fast four-hart n1 (4 us) trips the row over it and not the row over the one-hart n1
        assert check_floors({**ok, ("smp4", "pair_scaling_futex_n1"): (4_000, "ns")}, f.name) == [
            "smp4 pair_scaling_futex n2 over smp4 n1: scaling x0.04 is below the floor x0.50"], "the rows are independent"
        slow = {**ok, ("smp4", "pair_scaling_futex_n4"): (161_000 * 4, "ns")}
        assert check_floors(slow, f.name) == ["smp4 pair_scaling_futex n4 over smp1 n1: scaling x0.06 is below the floor x0.25"], "a collapse"
        assert check_floors({k: v for k, v in ok.items() if k[0] != "smp1"}, f.name) == [
            "smp4 pair_scaling_futex n4 over smp1 n1: a scaling floor is recorded but smp1 pair_scaling_futex_n1 did not run"], "no reference"
        assert check_floors(one, f.name) == [
            "smp4 pair_scaling_futex n4 over smp1 n1: a scaling floor is recorded but smp4 pair_scaling_futex_n4 did not run",
            "smp4 pair_scaling_futex n2 over smp4 n1: a scaling floor is recorded but smp4 pair_scaling_futex_n2 did not run"], "no series"
    finally:
        os.unlink(f.name)
    # The checked-in floors parse, every row is evaluated, every run they were set from clears them (bench/scaling.tsv's table: the four
    # soaks and the local run of 2026-11-28, epic/stability 92f6c911), and the mutation that justifies them stays caught: the same kernel
    # with a 500 us futex_wake that only a multi-hart boot pays (its four-hart figures against the unmutated one-hart ones, mutation F)
    # trips the futex n4 row (x0.79 against 1.0) and, by 2%, the n2 row (x1.18 against 1.2: the floor is not to be lowered past it).
    here = os.path.dirname(os.path.abspath(__file__))
    floors = os.path.join(here, "..", "bench", "scaling.tsv")
    names = ["pair_scaling_futex_n2", "pair_scaling_futex_n4", "pair_scaling_channel_call_n2", "pair_scaling_channel_call_n4"]

    def run_of(one, four):
        return {**{("smp1", k): (v, "ns") for k, v in zip(names, one)}, **{("smp4", k): (v, "ns") for k, v in zip(names, four)}}

    recorded = {
        "soak 45199049626": run_of([653917, 640568, 1255627, 1262817], [54981, 400665, 1525126, 1686154]),
        "soak 45220783939": run_of([608840, 614955, 1195422, 1233528], [306390, 331405, 1281454, 1808143]),
        "soak 45526124119": run_of([419646, 305097, 612641, 591566], [170517, 156567, 550368, 690062]),
        "soak 46172626198": run_of([734005, 760914, 1354470, 1533823], [363479, 451409, 1447197, 1865657]),
        "local 92f6c911": run_of([296201, 296021, 556912, 567009], [126869, 108009, 425163, 510791]),
    }
    for what, r in recorded.items():
        seen = []
        assert check_floors(r, floors, seen) == [], (what, check_floors(r, floors))
        assert seen == ["smp4 pair_scaling_futex n2 over smp1 n2", "smp4 pair_scaling_futex n4 over smp1 n4",
                        "smp4 pair_scaling_channel_call n2 over smp1 n2", "smp4 pair_scaling_channel_call n4 over smp1 n4"], seen
    late = {**recorded["local 92f6c911"], ("smp4", "pair_scaling_futex_n2"): (251948, "ns"), ("smp4", "pair_scaling_futex_n4"): (372580, "ns")}
    assert [p.split(":")[0] for p in check_floors(late, floors)] == [
        "smp4 pair_scaling_futex n2 over smp1 n2", "smp4 pair_scaling_futex n4 over smp1 n4"], check_floors(late, floors)
    # the latency-trace kernel's floors against the three os-latency soak pieces recorded in bench/scaling-latency.tsv
    latency = os.path.join(here, "..", "bench", "scaling-latency.tsv")
    for cc in ([885103, 1032881, 1312175], [1250797, 1443870, 2152498], [1172987, 1466434, 1764240]):
        r = {("smp4", f"pair_scaling_channel_call_n{n}"): (v, "ns") for n, v in zip([1, 2, 4], cc)}
        seen = []
        assert check_floors(r, latency, seen) == [] and len(seen) == 2, (cc, check_floors(r, latency), seen)
    with tempfile.NamedTemporaryFile("w", suffix=".tsv", delete=False) as f:
        f.write("smp4\tpair_scaling_futex\t4\tsmp1\t4\tx\n")
    try:
        try:
            check_floors({}, f.name)
            raise AssertionError("a floor that is not a number is refused")
        except SystemExit as e:
            assert "not a number" in str(e), e
    finally:
        os.unlink(f.name)
    zero = {**recorded["local 92f6c911"], ("smp4", "pair_scaling_futex_n4"): (0, "ns")}
    assert any("is 0 ns" in p for p in check_floors(zero, floors)), check_floors(zero, floors)
    # T195: where a run and its baseline were measured
    here = {"machine": "Darwin arm64 Apple M2", "qemu": "11.1.3"}
    assert provenance_note(here, dict(here)) is None, "the same machine and QEMU say nothing"
    other = provenance_note(here, {"machine": "Linux x86_64 AMD EPYC 7763", "qemu": "10.2.1 (Debian 1:10.2.1+ds-1ubuntu3.3)"})
    assert other and "different machines and QEMU versions" in other and "AMD EPYC 7763" in other and "Apple M2" in other, other
    q = provenance_note(here, {"machine": "Darwin arm64 Apple M2", "qemu": "10.2.1"})
    assert q and "different QEMU versions" in q and "machines" not in q.split("(")[0], q
    m = provenance_note(here, {"machine": "Linux x86_64 AMD EPYC 7763", "qemu": "11.1.3"})
    assert m and "different machines" in m and "QEMU versions" not in m.split("(")[0], m
    none = provenance_note(here, {})
    assert none and "does not say which machine" in none, none
    with tempfile.NamedTemporaryFile("w", suffix=".tsv", delete=False) as f:
        f.write("#@ machine: Linux x86_64 AMD EPYC 7763\n#@ qemu: 11.1.3\n# a comment: not provenance\nsmp1\tthread_create_join\t5\tns\n")
    try:
        assert load_provenance(f.name) == {"machine": "Linux x86_64 AMD EPYC 7763", "qemu": "11.1.3"}, load_provenance(f.name)
        assert load(f.name) == {("smp1", "thread_create_join"): (5, "ns")}, "the provenance lines are not rows"
    finally:
        os.unlink(f.name)
    p = provenance()
    assert p["machine"] and p["qemu"], p
    print("bench_compare self-test passed")


def main(argv):
    if argv[1:] == ["--self-test"]:
        return self_test() or 0
    if argv[1:] == ["--provenance"]:
        for k, v in provenance().items():
            print(f"#@ {k}: {v}")
        return 0
    args = [a for a in argv[1:] if not a.startswith("--")]
    prefix = ""
    if "--prefix" in argv:
        prefix = argv[argv.index("--prefix") + 1]
        args = [a for a in args if a != prefix]
    max_ratio = 3.0
    if "--max-ratio" in argv:
        max_ratio = float(argv[argv.index("--max-ratio") + 1])
        args = [a for a in args if a != argv[argv.index("--max-ratio") + 1]]
    floors = None
    if "--scaling-floor" in argv:
        floors = argv[argv.index("--scaling-floor") + 1]
        args = [a for a in args if a != floors]
    if not 1 <= len(args) <= 2:
        print(__doc__, file=sys.stderr)
        return 2
    run = load(args[0], prefix)
    base_path = args[1] if len(args) == 2 else "bench/baseline.tsv"
    base = load(base_path, prefix)
    note = provenance_note(load_provenance(args[0]) or provenance(), load_provenance(base_path))
    if note:
        print(note)
    problems = compare(run, base, max_ratio)
    scaling(run)  # (printed for reading: SCHED-SMP-SPEC 5.2's figure, not a gate)
    if floors:
        problems += check_floors(run, floors)
    if problems:
        print("\nbenchmark problems:", *problems, sep="\n  ", file=sys.stderr)
        if note:
            print(note, file=sys.stderr)
        return 1
    print("benchmarks within the baseline")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
