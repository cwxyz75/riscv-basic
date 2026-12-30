#!/usr/bin/env python3
"""Every test of the suite runs in exactly one CI job of each boot family (TESTING.md, Budgets).

A job that was split (a smoke shard, a slice of a kernel-only boot) must leave every test it ran in one of its parts, and in no more than one.
This reads what CI runs (`.github/workflows/ci.yml`: the jobs and their `make` targets), the boot each target starts (the `Makefile` recipe's
`OS_SHARD`, `OS_KPART`, `OS_KSLICE`, `OS_KFAST`, `OS_SMP`, `OS_RAM`, `OS_RELEASE_SUITE` and the kernel it boots), and asks the harness
(`scripts/os_boot_test.py`, in a process of its own per boot: it reads its environment at import) which tests of the suite that boot runs. Then:

  * suite shards (`OS_SHARD` a to m but k, no slice): every test of the suite is in exactly one shard job, except that the image fetches (`fetch_*`)
    go with every shard that needs them, and the two soak-only boots' tests (`x`, `e`) run in none of the gate's jobs;
  * kernel-only boots (`OS_SHARD=k`): the jobs of one kernel and machine (the same kernel binary, harts, RAM, `kfast`, release content) are the
    parts of one boot (its `OS_KPART` halves and `OS_KSLICE` slices): together they run every Kernel test that boot runs, each in exactly one of them.

It also checks the feature gate's build of the host tests, which is in two halves in two jobs (`compile_test_parts`).

`--list` prints every test of the suite with the jobs that run it. Exit status 1 on any violation.
"""
import fnmatch
import json
import os
import re
import subprocess
import sys

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
ENV_KEYS = ("OS_SHARD", "OS_KPART", "OS_KSLICE", "OS_KFAST", "OS_SMP", "OS_RAM", "OS_RELEASE_SUITE")


def ci_jobs():
    """[(job name, [make targets])] of ci.yml, read without a YAML library (the jobs are flat: `name:` and `run: make x`)."""
    text = open(os.path.join(ROOT, ".github/workflows/ci.yml")).read()
    jobs = []
    for m in re.finditer(r"^  ([a-z0-9-]+):\n((?:(?:    .*)?\n)+)", text, re.M):
        body = m.group(2)
        name = re.search(r"^    name: (.*)$", body, re.M)
        targets = re.findall(r"^\s+(?:- )?run: make ([a-z0-9-]+)\s*$", body, re.M)
        if name and targets:
            jobs.append((name.group(1).strip(), targets))
    return jobs


def make_vars(makefile):
    out = {}
    for m in re.finditer(r"^([A-Z_]+)\s*:?=\s*(.*)$", makefile, re.M):
        out[m.group(1)] = m.group(2).strip()
    return out


def boots_of(target, makefile, variables):
    """The `os_boot_test.py` lines of a target's recipe (and of the recipes of its prerequisites that are not builds), as (env dict, elf)."""
    m = re.search(rf"^{re.escape(target)}:(?!=)[^\n]*\n((?:\t[^\n]*\n|#[^\n]*\n)*)", makefile, re.M)
    if not m:
        return []
    out = []
    for line in m.group(1).split("\n"):
        if "os_boot_test.py" not in line or any(f in line for f in ("--selftest-k", "--expect-panic", "--neg ", "--selftest")):
            continue
        env = dict(re.findall(r"\b(OS_[A-Z_]+)=(\"[^\"]*\"|\S+)", line))
        env = {k: v.strip('"') for k, v in env.items()}
        elf = re.search(r"os_boot_test\.py\s+(\S+)", line).group(1)
        elf = re.sub(r"\$\((\w+)\)", lambda x: variables.get(x.group(1), x.group(0)), elf)
        out.append((env, elf))
    return out


def tests_of_boot(env):
    """The tests of the suite this boot runs, from the harness in a process with this boot's environment."""
    code = (
        "import sys, json; sys.path.insert(0, 'scripts'); import os_boot_test as t\n"
        "universe = sorted(set(t.REQUIRED) | set(t.SUITE_TESTS))\n"
        "print(json.dumps([n for n in t.shard_required(universe) if n in t.SUITE_TESTS]))\n")
    e = {k: v for k, v in os.environ.items() if not k.startswith("OS_")}
    e.update({k: v for k, v in env.items() if k in ENV_KEYS})
    r = subprocess.run([sys.executable, "-c", code], cwd=ROOT, env=e, capture_output=True, text=True)
    if r.returncode:
        sys.exit(f"the harness refused {env}: {r.stderr.strip()}")
    return set(json.loads(r.stdout))


def kcore_test_files():
    """kcore's integration tests are in two jobs (`host` and `host (kcore, part 2)`, by the file name's first letter): every file is in exactly one."""
    text = open(os.path.join(ROOT, ".github/workflows/ci.yml")).read()
    patterns = re.findall(r"cargo test -p kcore\b[^\n]*?--test '([^']+)'", text)
    bad = []
    for f in sorted(os.listdir(os.path.join(ROOT, "kcore/tests"))):
        if not f.endswith(".rs"):
            continue
        hits = [p for p in patterns if fnmatch.fnmatchcase(f[:-3], p)]
        if len(hits) != 1:
            bad.append(f"kcore/tests/{f}: matched by {len(hits)} of the patterns of kcore's jobs {patterns}, not exactly one")
    return bad


def compile_test_parts(makefile):
    """The feature gate builds the host tests in two halves (`compile-tests-kcore` in `host`, `compile-tests-rest` in `build (release)`): together they are
    the crates `test` runs, none in both; `make compile-tests` is both; and ci.yml runs each once, in a step of the feature gate."""
    bad = []
    variables = make_vars(makefile)
    packages = lambda text: re.findall(r"-p (\S+)", text)
    halves = [packages(variables.get(v, "")) for v in ("COMPILE_PKGS_KCORE", "COMPILE_PKGS_REST")]
    both = halves[0] + halves[1]
    m = re.search(r"^test:\n\tcargo test ([^\n]*)$", makefile, re.M)
    run = set(packages(m.group(1))) if m else set()
    for p in sorted(run | set(both)):
        if p not in run or both.count(p) != 1:
            bad.append(f"compile-tests: {p} is {'in' if p in run else 'not in'} `test` and {both.count(p)} times in the two COMPILE_PKGS lists")
    m = re.search(r"^compile-tests:(.*)$", makefile, re.M)
    if not m or m.group(1).split() != ["compile-tests-kcore", "compile-tests-rest"]:
        bad.append("Makefile: `compile-tests` must be exactly `compile-tests-kcore compile-tests-rest`")
    for half, var in (("compile-tests-kcore", "COMPILE_PKGS_KCORE"), ("compile-tests-rest", "COMPILE_PKGS_REST")):
        if not re.search(rf"^{half}:\n\tcargo test --no-run \$\({var}\)$", makefile, re.M):
            bad.append(f"Makefile: `{half}` must be `cargo test --no-run $({var})`")
    return bad + compile_test_steps(open(os.path.join(ROOT, ".github/workflows/ci.yml")).read())


def compile_test_steps(ci):
    """Each half is a live step of its own job, after the job's warnings-are-errors step, and both jobs run on every change that is not documentation."""
    bad = []
    job_if = "if: ${{ !cancelled() && (needs.changes.result != 'success' || needs.changes.outputs.docs_only != 'true') }}"
    for job, half in (("host", "compile-tests-kcore"), ("build-release", "compile-tests-rest")):
        m = re.search(rf"^  {job}:\n((?:(?:    .*)?\n)+)", ci, re.M)
        # (comment lines out first)
        live = "\n".join(l for l in (m.group(1) if m else "").split("\n") if l.strip() and not l.lstrip().startswith("#"))
        head, *steps = re.split(r"^      - ", live, flags=re.M)
        steps = [[l.strip() for l in s.split("\n") if l.strip()] for s in steps]
        deny = [i for i, s in enumerate(steps) if "run: sh scripts/ci_deny_warnings.sh" in s and not any(l.startswith("if:") for l in s)]
        build = [i for i, s in enumerate(steps) if len(s) == 5 and s[0].startswith("name: ") and s[1:] ==
                 ["if: ${{ needs.changes.outputs.smoke != 'true' }}", "env:", "CARGO_PROFILE_DEV_DEBUG: '0'", f"run: make {half}"]]
        if f"    {job_if}" not in head.split("\n") or "continue-on-error" in live or len(build) != 1 or not deny or deny[0] > build[0]:
            bad.append(f"ci.yml: job {job} must run `make {half}` in one feature-gate step, after ci_deny_warnings.sh, with no `continue-on-error`, under `{job_if}`")
    return bad


def compile_test_self_test():
    """The faults `compile_test_steps` must refuse, planted in the real ci.yml."""
    ci = open(os.path.join(ROOT, ".github/workflows/ci.yml")).read()
    assert compile_test_steps(ci) == [], compile_test_steps(ci)
    release = ci[ci.index("\n  build-release:\n"):ci.index("\n  kernel:\n")]
    step = release[release.index("      - name: Build the host tests"):release.index("make compile-tests-rest\n") + len("make compile-tests-rest\n")]
    plants = {
        "the step commented out": release.replace(step, "".join("# " + l for l in step.splitlines(True))),
        "the step gone": release.replace(step, ""),
        "the job limited to the OS track": release.replace("needs.changes.outputs.docs_only != 'true'", "needs.changes.outputs.os == 'true'"),
        "a failure swallowed": release.replace("        run: make compile-tests-rest", "        continue-on-error: true\n        run: make compile-tests-rest"),
        "warnings not errors": release.replace("run: sh scripts/ci_deny_warnings.sh", "run: true"),
    }
    for what, text in plants.items():
        assert text != release and compile_test_steps(ci.replace(release, text)), f"not refused: {what}"
    moved = ci.replace(release, release.replace(step, "")).replace("\n  build:\n", "\n" + step + "\n  build:\n")
    assert compile_test_steps(moved), "not refused: the step in another job"


def main():
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    os.environ["OS_SHARD"] = ""
    import os_boot_test as t
    makefile = open(os.path.join(ROOT, "Makefile")).read()
    variables = make_vars(makefile)
    suite = set(t.SUITE_TESTS)
    soak_only = {t.EXHAUST_TEST, "counters_refuse_at_their_end", "counters_stop_at_the_end"}
    runs = []  # (job, target, env, elf, tests)
    for job, targets in ci_jobs():
        for target in targets:
            for env, elf in boots_of(target, makefile, variables):
                runs.append((job, target, env, elf, tests_of_boot(env)))
    compile_test_self_test()
    bad = kcore_test_files() + compile_test_parts(makefile)
    who = {n: [] for n in suite}
    for job, _, _, _, tests in runs:
        for n in tests:
            who[n].append(job)
    # suite shards: every test in exactly one job (the fetches go with each shard that needs them)
    shards = [r for r in runs if r[2].get("OS_SHARD") in tuple("abcdfghijlm") and not r[2].get("OS_KSLICE")]
    names = sorted({r[0] for r in shards})
    # (the nine tests of `SWAP_HALF_ONLY` run in the swap half of the four-hart kernel-only boot and in no shard: the kernel-only check below holds them)
    for n in sorted(suite - soak_only - set(t.SWAP_HALF_ONLY)):
        jobs = sorted({r[0] for r in shards if n in r[4]})
        if n.startswith("fetch_"):
            if not jobs:
                bad.append(f"{n}: no smoke shard runs it")
        elif len(jobs) != 1:
            bad.append(f"{n}: run by {len(jobs)} smoke shard jobs {jobs}, not exactly one")
    # kernel-only boots: the jobs of one kernel and machine are the parts of one boot
    groups = {}
    for r in runs:
        if r[2].get("OS_SHARD") == "k":
            e = r[2]
            # (one machine: the same kernel and every setting but the part and the slice; the counts boot has its own settings, so it is a boot of its own)
            key = (r[3], e.get("OS_SMP", ""), e.get("OS_KFAST", ""), e.get("OS_RAM", ""), e.get("OS_RELEASE_SUITE", ""),
                   tuple(sorted((k, v) for k, v in e.items() if k not in ("OS_SHARD", "OS_KPART", "OS_KSLICE", "OS_SMP", "OS_KFAST", "OS_RAM", "OS_RELEASE_SUITE"))))
            groups.setdefault(key, []).append(r)
    for key, rs in sorted(groups.items()):
        elf, smp, kfast, ram, rel = key[:5]
        whole_env = {"OS_SHARD": "k", "OS_SMP": smp or "1", "OS_KFAST": kfast, "OS_RAM": ram, "OS_RELEASE_SUITE": rel}
        whole_env.update({k: v for k, v in key[5]})
        want = tests_of_boot({k: v for k, v in whole_env.items() if v})
        if any(r[2].get("OS_KPART") == "swap" for r in rs):
            want |= {n for n in t.SWAP_HALF_ONLY if n in suite and not (kfast and n in t.SLOW_TESTS)}
        label = f"kernel-only boot of {elf} at {smp or '1'} harts{' (kfast)' if kfast else ''}{' ' + ram if ram else ''}{' release content' if rel else ''}"
        have = {}
        for job, _, env, _, tests in rs:
            for n in tests:
                have.setdefault(n, []).append(job)
        for n in sorted(want):
            if n.startswith("fetch_"):
                continue
            if n not in have:
                bad.append(f"{label}: {n} runs in none of its jobs {sorted({r[0] for r in rs})}")
            elif len(have[n]) != 1:
                bad.append(f"{label}: {n} runs in {len(have[n])} of its jobs {have[n]}")
        for n in sorted(set(have) - want):
            bad.append(f"{label}: {n} runs in {have[n]} but is not a test of that boot")
        for part in {r[2].get("OS_KPART", "") for r in rs}:
            slices = [r[2].get("OS_KSLICE", "") for r in rs if r[2].get("OS_KPART", "") == part]
            if any(slices):
                n = {x.split("/")[1] for x in slices}
                if len(n) != 1 or sorted(int(x.split("/")[0]) for x in slices) != list(range(int(next(iter(n))))):
                    bad.append(f"{label}, part {part or 'whole'}: its slices {slices} are not every slice of one denominator")
    if "--list" in sys.argv:
        for n in sorted(suite):
            print(n, "\t", "; ".join(who[n]) or "(no gate job: soak only)")
    if bad:
        print("job coverage check FAILED:")
        for b in bad:
            print("  " + b)
        return 1
    print(f"job coverage check passed: {len(suite - soak_only - set(t.SWAP_HALF_ONLY))} tests of the suite, each in exactly one of the smoke shard jobs {names}; "
          f"{len(groups)} kernel-only boots, {sum(len(v) for v in groups.values())} jobs, every Kernel test in exactly one job of its boot")
    return 0


if __name__ == "__main__":
    sys.exit(main())
