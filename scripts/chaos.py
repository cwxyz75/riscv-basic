#!/usr/bin/env python3
"""Schedule perturbation runs (KT7): boot the kernel-only shard of a `chaos` kernel once per (seed, hart count) and report the failures.
Usage: chaos.py ELF SEEDS [--smp 2,4,8] [--jobs N] [--expect-fail] [--dry-run [--cores C] [--others H]]
  SEEDS is `A..B` (inclusive) or `A,B,C`. Each boot is `OS_SHARD=k OS_SMP=<n> OS_CHAOS_SEED=<seed> os_boot_test.py ELF`. A failing seed
  prints `FAIL seed=<s> smp=<n>` and keeps its log under target/chaos/. Without --expect-fail the exit status is 1 if anything failed.
  With --expect-fail (a negative-control kernel) the run stops at the first failing boot, prints how many seeds it took, and exits 0 only
  if one failed. Overnight tier (OD142): the owner starts `make os-chaos`; the controls are run by hand once, for the record.
  Harts and cores (OD183): the boots run side by side (at most --jobs, default SOAK_JOBS or 3) only while the harts in flight fit the
  host's cores; a boot waits until it fits. The default hart counts leave out those above the cores, and say so first and last; an
  explicit --smp with a count above the cores is refused. Other emulators already running on the host count against the cores: a run
  with a hart count that does not fit beside them is refused, and a boot the harness refuses stops the run. Every refusal exits 3
  (host_cores.REFUSED), as does a run left with no hart count at all. --dry-run runs the scheduler with made-up boots of a fraction of
  a second (no emulator), on this host's cores or --cores C, with H made-up harts of other boots in flight (--others H), and checks
  that the harts in flight never exceeded the budget. The last lines give the run's length and how many seeds of this size fit a
  120-minute piece on this host."""
import argparse, os, random, subprocess, sys, threading, time

here = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, here)
import host_cores  # noqa: E402

root = os.path.join(here, "..")
DEFAULT_SMP = "2,4,8"
ap = argparse.ArgumentParser()
ap.add_argument("elf")
ap.add_argument("seeds")
ap.add_argument("--smp", default=None)
ap.add_argument("--jobs", type=int, default=int(os.environ.get("SOAK_JOBS", "3")))
ap.add_argument("--expect-fail", action="store_true")
ap.add_argument("--dry-run", action="store_true")
ap.add_argument("--cores", type=int, default=None)
ap.add_argument("--others", type=int, default=None)
a = ap.parse_args()
if (a.cores is not None or a.others is not None) and not a.dry_run:
    sys.exit("chaos.py: --cores and --others are for --dry-run only (a real run counts the host's own)")


def parse_seeds(text):
    if ".." in text:
        lo, hi = text.split("..", 1)
        return list(range(int(lo), int(hi) + 1))
    return [int(x) for x in text.split(",")]


cores = a.cores if a.cores is not None else host_cores.host_cores()
override = host_cores.overridden()
smps = [int(x) for x in (a.smp or DEFAULT_SMP).split(",")]
over = [n for n in smps if n > cores]
notes = []
if over and not override:
    if a.smp is not None:
        print(f"chaos.py: refused ({host_cores.RULE}): --smp {a.smp} asks for {', '.join(map(str, over))} harts and this host has "
              f"{cores} cores; run them on a host with {max(over)} cores or more ({host_cores.OVERRIDE}=1 for an experiment)",
              file=sys.stderr)
        sys.exit(host_cores.REFUSED)
    smps = [n for n in smps if n <= cores]
    notes.append(f"chaos: NOT RUN at {', '.join(map(str, over))} harts: this host has {cores} cores ({host_cores.RULE}); the "
                 f"{max(over)}-hart boots need a host with {max(over)} cores or more")
elif over:
    notes.append(f"chaos: OVERCOMMITTED ({host_cores.OVERRIDE}=1): boots of {', '.join(map(str, over))} harts on a host with {cores} "
                 "cores, each alone; their timing results are not evidence")
for n in notes:
    print(n, flush=True)
if not smps:
    print(f"chaos: refused ({host_cores.RULE}): no hart count of {a.smp or DEFAULT_SMP} fits this host's {cores} cores, so the run "
          "would boot nothing", file=sys.stderr)
    sys.exit(host_cores.REFUSED)

# the harts of the emulators already running here count against the cores
others = (a.others or 0) if a.dry_run else sum(t for _, _, t in host_cores.in_flight())
budget = cores - others
if others and max(smps) > budget and not override:
    print(f"chaos: refused ({host_cores.RULE}): {others} harts are in flight in other boots on this host of {cores} cores, so a "
          f"boot of {max(smps)} harts does not fit; wait for them to end", file=sys.stderr)
    sys.exit(host_cores.REFUSED)

logdir = os.path.join(root, "target", "chaos")
os.makedirs(logdir, exist_ok=True)
fake = random.Random(1)


def boot(seed, smp):
    """(passed, refused)"""
    if a.dry_run:
        time.sleep(fake.uniform(0.01, 0.05) * smp)
        return True, False
    env = {"OS_BOOT_STALL": "400", **os.environ, "OS_SHARD": "k", "OS_SMP": str(smp), "OS_CHAOS_SEED": str(seed)}
    r = subprocess.run([sys.executable, os.path.join(here, "os_boot_test.py"), a.elf], capture_output=True, text=True, env=env)
    if r.returncode == host_cores.REFUSED:
        print(r.stderr.strip()[-600:], file=sys.stderr, flush=True)
        return False, True
    if r.returncode != 0:
        with open(os.path.join(logdir, f"seed{seed}-smp{smp}.log"), "w") as f:
            f.write(r.stdout + "\n--- stderr ---\n" + r.stderr)
    return r.returncode == 0, False


seeds = parse_seeds(a.seeds)
jobs = 1 if a.expect_fail else max(1, a.jobs)
pending = [(g, s, n) for g, s in enumerate(seeds) for n in smps]  # (g: the seed's place, for the scheduler's look-ahead)
cond = threading.Condition()
state = {"flight": 0, "running": 0, "worst": 0, "done": 0, "stop": False, "refused": 0}
failed = []
started = time.monotonic()


def worker(seed, smp, flight_at_start):
    t0 = time.monotonic()
    try:
        ok, refused = boot(seed, smp)
    except Exception as e:  # (the bookkeeping below must run, or the scheduler waits for this boot for ever)
        print(f"chaos: the boot of seed {seed} at {smp} harts raised {e!r}", file=sys.stderr, flush=True)
        try:
            with open(os.path.join(logdir, f"seed{seed}-smp{smp}.log"), "w") as f:
                f.write(f"chaos.py: the boot raised {e!r}\n")
        except OSError:
            pass
        ok, refused = False, False
    secs = time.monotonic() - t0
    with cond:
        state["flight"] -= smp
        state["running"] -= 1
        state["done"] += 1
        if refused:
            state["refused"] += 1
            state["stop"] = True
            print(f"REFUSED seed={seed} smp={smp}: the harness refused the boot (another emulator on this host?); the run stops",
                  flush=True)
        elif ok:
            print(f"ok   seed={seed} smp={smp} ({secs:.0f} s; {flight_at_start} of {budget} harts in flight)", flush=True)
        else:
            failed.append((seed, smp))
            print(f"FAIL seed={seed} smp={smp} (log target/chaos/seed{seed}-smp{smp}.log; {secs:.0f} s)", flush=True)
            if a.expect_fail:
                print(f"the negative control failed at its boot number {state['done']} (seed {seed}, smp {smp})")
                state["stop"] = True
        cond.notify_all()


threads = []
with cond:
    while True:
        while pending and not state["stop"]:
            i = host_cores.pick([(g, n) for g, _, n in pending], state["flight"], budget) if state["running"] < jobs else None
            if i is None:
                break
            _, seed, smp = pending.pop(i)
            state["flight"] += smp
            state["running"] += 1
            state["worst"] = max(state["worst"], state["flight"])
            th = threading.Thread(target=worker, args=(seed, smp, state["flight"]), daemon=True)
            threads.append(th)
            th.start()
        if state["running"] == 0 and (not pending or state["stop"]):
            break
        cond.wait()
for th in threads:
    th.join()

done, secs = state["done"], time.monotonic() - started
for n in notes:
    print(n)
print(f"harts in flight: at most {state['worst']} of {budget} (the host's {cores} cores"
      + (f", less {others} in other boots)" if others else ")"))
per_seed = secs / max(1, done / max(1, len(smps)))
print(f"{done - len(failed) - state['refused']}/{done} boots passed in {secs / 60:.1f} min"
      + (f"; at {per_seed:.0f} s a seed (smp {','.join(map(str, smps))}), about {int(7200 // per_seed)} seeds fit a 120-minute piece "
         "on this host" if done and not a.dry_run else ""))
if state["refused"]:
    sys.exit(host_cores.REFUSED)
if state["worst"] > budget and not override:
    print("chaos: the scheduler let the harts in flight exceed the cores: a defect of chaos.py", file=sys.stderr)
    sys.exit(1)
if a.expect_fail:
    if failed:
        sys.exit(0)
    print("the negative control never failed: the perturbation did not expose it")
    sys.exit(1)
sys.exit(1 if failed else 0)
