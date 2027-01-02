#!/usr/bin/env python3
"""Contract-document checks (T55): nobody reads the code, so the documents are the contract, and a
document that says something false is a bug. This cannot prove the documents right; it keeps the known-stale
statements from coming back and checks the decision log's bookkeeping.

Usage: check_docs.py               (run from anywhere; exits 1 with a list of problems)
       check_docs.py --self-test   (the rules for the soak and overnight workflows' dispatch inputs, on planted workflows)
"""
import os
import re
import sys

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")


def read(name):
    with open(os.path.join(ROOT, name), encoding="utf-8") as f:
        return f.read()


# Phrases that were true once and are false now: (file, phrase, why)
STALE = [
    ("docs/reference/SYSCALLS.md", "The kernel takes no lock", "syscalls run under the big kernel lock (OD60)"),
    ("docs/reference/SYSCALLS.md", "which do not exist yet", "per-job quotas exist (S4.5)"),
    ("docs/reference/INVARIANTS.md", "(single hart)", "the scheduler state is under the big kernel lock (C6)"),
    ("CLAUDE.md", "S7 (libc, futexes, BASIC and Lua as userland programs) is specified", "S7 is done"),
    ("CLAUDE.md", "both\n  normal and icount modes", "icount runs only one hart (T21)"),
]


GATE_BUDGET_MINUTES = 10  # TESTING.md: every job of ci.yml may take at most this long (the jobs run side by side)
# TESTING.md, "Budgets": the one exception, the tool-build job (CI's QEMU into the cache: seconds when warm, a build when cold). It runs no
# make target, starts nothing, and only calls the install action in `mode: fill`; every job that uses CI's QEMU needs it.
TOOL_BUILD_JOB, TOOL_BUILD_BUDGET_MINUTES = "qemu", 20
JOB_BUDGET_MINUTES = {"shell-test": 20, "shell-test-2": 20, "shell-test-3": 20}  # TESTING.md, "Budgets": the shell test grew past 10 minutes with OF5's ctest steps (2026-12-04)
# Soak targets that CI runs split into smaller jobs: the soak workflow may name the parts instead.
SOAK_SPLIT = {"os-boot-test": ["os-boot-test-main", "os-boot-test-rr", "os-boot-test-release"]}
# Targets besides the smoke ones that ci.yml may run: parts of a smoke target that CI runs as their own jobs.
# (the smoke boot is three parallel jobs, one per shard of the suite, and the release smoke is a fourth: OD121)
GATE_EXTRA = {"lint-host", "os-prebuild", "os-prebuild-release", "os-prebuild-abi", "os-boot-test-main", "os-boot-test-smoke-a", "os-boot-test-smoke-b", "os-boot-test-smoke-c", "os-boot-test-smoke-d", "os-boot-test-smoke-f", "os-boot-test-smoke-g", "os-boot-test-smoke-h", "os-boot-test-smoke-i", "os-boot-test-smoke-j", "os-boot-test-smoke-l", "os-boot-test-smoke-m", "os-ktest-small", "os-ktest-small-2", "os-ktest-2", "os-ktest-4", "os-ktest-4-2", "os-ktest-4-3", "os-ktest-4-4", "os-ktest-4-swap", "os-ktest-4-swap-2", "os-ktest-4-swap-3", "os-ktest-4-swap-4", "os-count-2", "os-ktest-big", "os-ktest-big-threads", "lint-target",
              "os-boot-test-fail-demo", "os-boot-test-fail-demo-2", "os-boot-test-fail-demo-3"}  # the harness check, when the harness itself changed
# What in a recipe means "this starts the emulator" (or a script that does).
BOOTS_RE = re.compile(r"qemu-system|\$\(QEMU\)|os_boot_test\.py|os_repeat\.py|chaos\.py|_test\.py|netd_oom_boot\.sh")
SMOKE_IF = "needs.changes.outputs.smoke == 'true'"


TARGET_VAR_RE = re.compile(r"(?:(?:export|override|private)\s+)*[A-Za-z_]\w*\s*(?::{0,2}|\?|\+)=")


def make_var(makefile, name):
    m = re.search(rf"^{name}\s*:?=\s*(.*)$", makefile, re.M)
    out = []
    for w in (m.group(1).split() if m else []):
        ref = re.fullmatch(r"\$\((\w+)\)", w)
        out += make_var(makefile, ref.group(1)) if ref else [w]
    return out


def make_rules(makefile):
    """target -> (prerequisites and `$(MAKE) x` calls, recipe text)."""
    rules, cur = {}, None
    for line in makefile.splitlines():
        m = re.match(r"^([A-Za-z0-9_-]+):(?!=)\s*(.*)$", line)
        if m and TARGET_VAR_RE.match(m.group(2)):
            continue  # (a target-specific variable: not a rule)
        if m:
            cur = m.group(1)
            rules[cur] = ([d for d in m.group(2).split() if re.fullmatch(r"[A-Za-z0-9_-]+", d)], "")
        elif line.startswith("\t") and cur:
            deps, recipe = rules[cur]
            deps += re.findall(r"\$\(MAKE\)\s+([a-z][A-Za-z0-9_-]*)", line)
            rules[cur] = (deps, recipe + line + "\n")
        elif line.strip() and not line.startswith("#"):
            cur = None
    return rules


def boots(rules, target, seen=None):
    """Does building this target start the emulator, itself or through anything it depends on?"""
    seen = set() if seen is None else seen
    if target in seen or target not in rules:
        return False
    seen.add(target)
    deps, recipe = rules[target]
    return bool(BOOTS_RE.search(recipe)) or any(boots(rules, d, seen) for d in deps)


# A recipe line that runs a test: `cargo test` (not `--no-run`, which only builds), Miri, nextest, a negative control. The docs check's own
# script self-tests (`--self-test`) are not tests of the system: the `docs` job and `docs-check` run them on every change.
TESTS_RE = re.compile(r"cargo\s+(?:\+\S+\s+)?(?:test|miri|nextest)\b(?![^\n]*--no-run)|neg_control\.sh|verify_demo_images")


def runs_tests(rules, target, seen=None):
    """Does this target run a test, itself or through anything it depends on? (OD405: the feature gate only builds.)"""
    seen = set() if seen is None else seen
    if target in seen or target not in rules:
        return False
    seen.add(target)
    deps, recipe = rules[target]
    return bool(TESTS_RE.search(recipe)) or any(runs_tests(rules, d, seen) for d in deps)


def check_ci_qemu(wf, text, rules):
    """CI's QEMU (TEST-TOOLS.md): a job that boots gets QEMU only from the install action (never `qemu: 'false'`, never apt), and a job
    that uses CI's QEMU needs the tool-build job that fills the cache, so it cannot start before the entry exists."""
    out = []
    for job in re.split(r"^  (?=[a-z][\w-]*:\s*$)", text.split("\njobs:\n", 1)[-1], flags=re.M):
        name = job.split(":", 1)[0].strip()
        if name == TOOL_BUILD_JOB:
            continue
        targets = " ".join(re.findall(r"^\s*(?:- )?run: make (.*)$", job, re.M)).split()
        targets += re.findall(r"^\s+(?:[A-Z_]+=\S+ )*make ([a-z][\w-]*)", job, re.M)
        uses = "uses: ./.github/actions/install-qemu" in job and "qemu: 'false'" not in job
        if (any(boots(rules, t) for t in targets if "$" not in t) or BOOTS_RE.search(job)) and not uses:
            out.append(f"{wf}: job {name} boots but does not install CI's QEMU (the install action, without `qemu: 'false'`)")
        if uses:
            needs = re.search(r"^    needs:\s*(.*)$", job, re.M)
            if not needs or not re.search(rf"(?<![\w-]){TOOL_BUILD_JOB}(?![\w-])", needs.group(1)):
                out.append(f"{wf}: job {name} uses CI's QEMU but does not need the job `{TOOL_BUILD_JOB}` that fills the cache")
    return out


def check_suite_sources(wf, text):
    """A soak or overnight job that boots (it installs CI's QEMU and runs `make`) fetches the Open POSIX Test Suite first: without the sources the boot
    image has a stub and the suite's `open_posix_fork_cases_match_the_host` fails (overnight run 49468853952, the allocation-failure job)."""
    out = []
    for job in re.split(r"^  (?=[a-z][\w-]*:\s*$)", text.split("\njobs:\n", 1)[-1], flags=re.M):
        name = job.split(":", 1)[0].strip()
        boots_here = "uses: ./.github/actions/install-qemu" in job and re.search(r"^\s*(?:- )?(?:run: )?(?:[A-Z_]+=\S+ )*make [a-z$]", job, re.M)
        fetches = "uses: ./.github/actions/fetch-posixtest" in job or re.search(r'FETCH_ONLY="[^"]*\bposixtest\b[^"]*" make fetch-third-party', job)
        if boots_here and not fetches:
            out.append(f"{wf}: job {name} boots but does not fetch the Open POSIX Test Suite (the fetch-posixtest action)")
    return out


# The tests that need the sources `make suite-sources` fetches (the Open POSIX Test Suite, SQLite): the boot image has a stub without them.
SOURCE_TEST_RE = re.compile(r'"(open_posix_\w+|two_sqlite_writers_keep_the_database_whole)"')
# A recipe line that boots the suite's own tests: not a negative control, an expected panic, one failing test or a broken expectation.
SUITE_BOOT_RE = re.compile(r"(os_boot_test|s4e_shell_test|os_repeat|chaos)\.py(?![^\n]*(--neg|--expect-panic|--one-fails|--break-expectation|--selftest))")


def shards_without_sources(boot_script):
    """The values of `OS_SHARD` whose boot runs no test that needs the fetched sources, from the shard lists of `scripts/os_boot_test.py`."""
    lists = {m.group(1).lower(): set(SOURCE_TEST_RE.findall(m.group(2))) for m in re.finditer(r"^SHARD_([A-Z])_TESTS = \[(.*?)\]", boot_script, re.M | re.S)}
    listed = set().union(*lists.values()) if lists else set()
    # (`a` is what is left, and `b` the network tests; `e` and `x` run one test of their own)
    without = {s for s, tests in lists.items() if not tests} | {"b", "e", "x"}
    needed = set(SOURCE_TEST_RE.findall(boot_script))
    return without | ({"a"} if needed <= listed else set())


def runs_source_tests(recipe, without):
    for line in recipe.splitlines():
        shard = re.search(r"\bOS_SHARD=(\w)", line)
        if SUITE_BOOT_RE.search(line) and not (shard and shard.group(1) in without):
            return True
    return False


def check_suite_source_targets(makefile, boot_script, ci):
    """A make target that boots a test needing the fetched sources has them first (`suite-sources`, before anything that builds the boot image),
    and a job of ci.yml that runs such a target restores them from the cache (the fetch-posixtest action)."""
    rules, without, out = make_rules(makefile), shards_without_sources(boot_script), []
    for m in re.finditer(r"^([A-Za-z0-9_-]+):(?!=)[ \t]*(.*)$", makefile, re.M):
        if TARGET_VAR_RE.match(m.group(2)):
            continue
        deps, recipe = rules.get(m.group(1), ([], ""))
        refs = [d for w in re.findall(r"\$\((\w+)\)", m.group(2)) for d in make_var(makefile, w)]
        rules[m.group(1)] = (deps + refs, recipe)

    def order(target, seen):
        """The targets in the order make builds them."""
        if target in seen or target not in rules:
            return []
        seen.add(target)
        return [t for d in rules[target][0] for t in order(d, seen)] + [target]

    for target, (_, recipe) in rules.items():
        built = order(target, set())
        if runs_source_tests(recipe, without) and "suite-sources" not in built:
            out.append(f"Makefile: {target} boots a test that needs the fetched sources but does not depend on `suite-sources`")
        if "suite-sources" in built:
            early = [t for t in built[:built.index("suite-sources")] if "user_cargo.sh" in rules[t][1]]
            if early:
                out.append(f"Makefile: {target} builds the boot image ({early[0]}) before `suite-sources`: put it first among the prerequisites")
    for job in re.split(r"^  (?=[a-z][\w-]*:\s*$)", ci.split("\njobs:\n", 1)[-1], flags=re.M):
        name = job.split(":", 1)[0].strip()
        targets = re.findall(r"^\s*(?:- )?(?:run: )?(?:[A-Z_]+=\S+ )*make ([a-z][\w-]*)", job, re.M)
        fetches = "uses: ./.github/actions/fetch-posixtest" in job or re.search(r'FETCH_ONLY="[^"]*\bposixtest\b[^"]*" make fetch-third-party', job)
        for t in targets:
            if "suite-sources" in order(t, set()) and not fetches:
                out.append(f"ci.yml: job {name} runs `make {t}`, which needs the fetched sources, without the fetch-posixtest action")
    return out


# T283 (STAB0): the soak and overnight workflows take dispatch inputs that run one target as a piece of at most two hours. The only
# trigger is a manual dispatch; the inputs are these, strings that default to empty; the `piece` job runs only when `target` is set,
# within PIECE_BUDGET_MINUTES, and only `make <tier>-piece`, which refuses a target outside the tier; every other job (but the tool-build
# job) runs only when it is not set, so a dispatch with no inputs is the whole tier as before.
PIECE_INPUTS = {"soak.yml": {"target"}, "overnight.yml": {"target", "chaos_seeds", "n", "pkg", "shard"}}
PIECE_TARGET = {"soak.yml": "soak-piece", "overnight.yml": "overnight-piece"}
PIECE_BUDGET_MINUTES = 120
PIECE_IF, WHOLE_IF = "inputs.target != ''", "inputs.target == ''"


def yaml_block(text, key, indent):
    """The lines under `key:` at `indent` spaces (up to the next line indented as much or less), or None when there is no such key."""
    lines = text.splitlines()
    for i, line in enumerate(lines):
        if re.fullmatch(rf" {{{indent}}}{re.escape(key)}:\s*(#.*)?", line):
            out = []
            for l in lines[i + 1:]:
                if l.strip() and not l.lstrip().startswith("#") and len(l) - len(l.lstrip()) <= indent:
                    break
                out.append(l)
            return out
    return None


def keys_at(lines, indent):
    return [m.group(1) for l in lines if (m := re.fullmatch(rf" {{{indent}}}([\w-]+):.*", l))]


def check_dispatch(name, text):
    """The triggers and the piece job of soak.yml or overnight.yml (OD142, T283)."""
    out = []
    on = yaml_block(text, "on", 0)
    if on is None:
        return [f"{name}: no `on:` block"]
    if re.search(r"^on:[ \t]*[^\s#]", text, re.M):
        out.append(f"{name}: `on:` must be a block with `workflow_dispatch:` alone (OD142)")
    for t in keys_at(on, 2):
        if t != "workflow_dispatch":
            out.append(f"{name}: the trigger `{t}` is forbidden; the owner starts it by hand, `workflow_dispatch` only (OD142)")
    wd = yaml_block("\n".join(on), "workflow_dispatch", 2) or []
    for k in keys_at(wd, 4):
        if k != "inputs":
            out.append(f"{name}: `workflow_dispatch` takes `inputs:` only, not `{k}`")
    inputs = yaml_block("\n".join(wd), "inputs", 4) or []
    names = keys_at(inputs, 6)
    for n in names:
        if n not in PIECE_INPUTS.get(name, set()):
            out.append(f"{name}: the dispatch input `{n}` is not one of the piece inputs {sorted(PIECE_INPUTS.get(name, set()))} (T283)")
        props = yaml_block("\n".join(inputs), n, 6) or []
        for k in keys_at(props, 8):
            if k not in ("description", "required", "default", "type"):
                out.append(f"{name}: the dispatch input `{n}` has `{k}`; an input is a description, `required: false`, `default: ''` and `type: string`")
        body = "\n".join(props)
        if not re.search(r"^ {8}type:\s*string\s*$", body, re.M) or not re.search(r"^ {8}required:\s*false\s*$", body, re.M) \
                or not re.search(r"^ {8}default:\s*''\s*$", body, re.M):
            out.append(f"{name}: the dispatch input `{n}` must be `type: string`, `required: false`, `default: ''` (empty: the whole tier)")
    if not names:
        return out
    if "target" not in names:
        out.append(f"{name}: the piece inputs need `target`")
    jobs = re.split(r"^  (?=[a-z][\w-]*:\s*$)", text.split("\njobs:\n", 1)[-1], flags=re.M)
    seen_piece = False
    for job in jobs:
        jname = job.split(":", 1)[0].strip()
        if not re.fullmatch(r"[a-z][\w-]*", jname) or jname == TOOL_BUILD_JOB:
            continue
        cond = re.search(r"^    if:\s*(.*)$", job, re.M)
        cond = cond.group(1).strip() if cond else ""
        if jname == "piece":
            seen_piece = True
            if cond != PIECE_IF:
                out.append(f"{name}: the piece job runs only when `target` is set (`if: {PIECE_IF}`)")
            t = re.findall(r"timeout-minutes:\s*(\d+)", job)
            if not t or any(int(x) > PIECE_BUDGET_MINUTES for x in t):
                out.append(f"{name}: the piece job needs `timeout-minutes` of at most {PIECE_BUDGET_MINUTES} (a piece is two hours, STAB0)")
            makes = re.findall(r"(?<![\w-])make\s+(?:-\S+\s+)*([a-z][\w-]*)", "\n".join(l for l in job.splitlines() if not l.lstrip().startswith("#")))
            if PIECE_TARGET[name] not in makes:
                out.append(f"{name}: the piece job must run `make {PIECE_TARGET[name]}` (which refuses a target outside the tier)")
            for m in makes:
                if m not in (PIECE_TARGET[name], "fetch-third-party"):
                    out.append(f"{name}: the piece job runs `make {m}`; it runs only `make {PIECE_TARGET[name]}`")
            # (an input may name the job, key a cache or set an environment variable; anywhere else, a script would see its text)
            if any("${{ inputs." in l and not re.match(r"\s*(?:- )?(?:name|key|[A-Z][A-Z0-9_]*):", l) for l in job.splitlines()):
                out.append(f"{name}: the piece job puts an input into a script's text; pass it through `env:`")
        elif WHOLE_IF not in cond:
            out.append(f"{name}: job {jname} must not run in a piece (`if: {WHOLE_IF}`), so a dispatch with no inputs is the whole tier")
    if not seen_piece:
        out.append(f"{name}: the dispatch inputs need a `piece` job")
    return out


def check_pieces(makefile, rules):
    """`make soak-piece` and `make overnight-piece` validate the piece against the tier's own targets (T283)."""
    out = []
    soak, night = make_var(makefile, "SOAK_TARGETS"), make_var(makefile, "OVERNIGHT_TARGETS")
    miri = make_var(makefile, "MIRI_SHARDS")
    allowed = {"soak-piece": set(soak) | {p for parts in SOAK_SPLIT.values() for p in parts} | set(miri), "overnight-piece": set(night)}
    lists = {"soak-piece": "SOAK_PIECES", "overnight-piece": "OVERNIGHT_TARGETS"}
    for target, var in lists.items():
        if target not in rules:
            out.append(f"Makefile: the target {target} is missing (T283)")
            continue
        recipe = rules[target][1]
        first = next((l for l in recipe.splitlines() if not l.strip().startswith("#")), "")
        if not re.search(rf'python3 scripts/tier\.py piece "\$\$PIECE" \$\({var}\)', first):
            out.append(f"Makefile: {target} must first check the piece with `python3 scripts/tier.py piece \"$$PIECE\" $({var})` (the shell's "
                       "variable: make's $(PIECE) would paste the input into the script before it is checked)")
        extra = set(make_var(makefile, var)) - allowed[target]
        if extra:
            out.append(f"Makefile: {var} names targets outside its tier: {sorted(extra)}")
    out += check_miri_shards(makefile, rules)
    return out


# The crates whose Miri run is split file by file across the shards: crate -> the Makefile's list prefix (`MIRI_KSYS_1`, ...).
MIRI_SPLIT = {"ksys": "MIRI_KSYS", "iommucore": "MIRI_IOMMU"}


def check_miri_shards(makefile, rules):
    """Miri runs as shards that each fit a two-hour piece (T283): every ksys and iommucore test file is in exactly one shard, every shard is a soak piece
    and a job of soak.yml's `miri` matrix, and `os-miri` runs them all."""
    out = []
    shards = make_var(makefile, "MIRI_SHARDS")
    if not shards:
        return ["Makefile: MIRI_SHARDS is missing (Miri runs as shards that fit a two-hour piece, T283)"]
    # (the crates Miri runs file by file: each file of their tests/ is in exactly one shard's list)
    for crate, var in MIRI_SPLIT.items():
        files = sorted(f[:-3] for f in os.listdir(os.path.join(ROOT, crate, "tests")) if f.endswith(".rs"))
        where = {}
        for i in range(1, len(shards) + 1):
            for t in make_var(makefile, f"{var}_{i}"):
                where.setdefault(t, []).append(i)
        for f in files:
            if len(where.get(f, [])) != 1:
                out.append(f"Makefile: {crate}/tests/{f}.rs is in {len(where.get(f, []))} of the {var}_n lists; it must be in exactly one (no Miri coverage lost)")
        for t in sorted(set(where) - set(files)):
            out.append(f"Makefile: {var}_n names {t}, which is not a file in {crate}/tests/")
    if "$(MIRI_SHARDS)" not in rules.get("os-miri", ("", ""))[1]:
        out.append("Makefile: os-miri must run every shard (`$(MAKE) $(MIRI_SHARDS)`): it is all of Miri, for a local run")
    if "os-miri" in make_var(makefile, "SOAK_PIECES"):
        out.append("Makefile: os-miri is longer than a piece; SOAK_PIECES names its shards instead")
    soakyml = read(".github/workflows/soak.yml")
    for i, s in enumerate(shards, 1):
        if s not in rules:
            out.append(f"Makefile: the Miri shard {s} has no rule")
        else:
            for crate, var in MIRI_SPLIT.items():
                if make_var(makefile, f"{var}_{i}") and f"$({var}_{i})" not in rules[s][1]:
                    out.append(f"Makefile: the Miri shard {s} must run the {crate} tests of {var}_{i}")
        if s not in make_var(makefile, "SOAK_PIECES"):
            out.append(f"Makefile: SOAK_PIECES must name the Miri shard {s}")
    # the crates Miri covers besides ksys, each in some shard
    recipes = "".join(rules.get(s, ("", ""))[1] for s in shards)
    for crate in ("abi", "kcore", "klock"):
        if not re.search(rf"miri test (?:-p \S+ )*-p {crate}\b", recipes):
            out.append(f"Makefile: no Miri shard runs `-p {crate}` (no Miri coverage lost)")
    # (the split crates' unit and doc tests, which no tests/ file list covers)
    for crate in MIRI_SPLIT:
        for kind in ("--lib", "--doc"):
            if not re.search(rf"miri test -p {crate} {kind}\b", recipes):
                out.append(f"Makefile: no Miri shard runs `-p {crate} {kind}` (no Miri coverage lost)")
    # (the `miri` job's own matrix, not a mention anywhere in the file: the header comment names the shards too)
    m = re.search(r"^  miri:\n(?:(?!^  \S).*\n)*?\s+shard:\s*\[([^\]]*)\]", soakyml, re.M)
    listed = [x.strip() for x in m.group(1).split(",")] if m else []
    if listed != shards:
        out.append(f"soak.yml: the `miri` job's `shard:` matrix is {listed}; it must be the Makefile's MIRI_SHARDS, {shards}")
    return out


def dispatch_self_test():
    """Planted workflows: the rules accept the piece inputs and refuse an extra trigger, a stray input, a piece job without its budget or
    its guard, and a whole-tier job that would also run in a piece; and the Miri shard rules on planted Makefiles and a planted matrix."""
    global read
    good = """on:
  workflow_dispatch:
    inputs:
      target:
        description: "one target"
        required: false
        default: ''
        type: string
      chaos_seeds:
        description: "seeds"
        required: false
        default: ''
        type: string

jobs:
  qemu:
    runs-on: ubuntu-latest
  chaos:
    needs: qemu
    if: inputs.target == ''
    timeout-minutes: 300
    steps:
      - run: make os-chaos
  piece:
    needs: qemu
    if: inputs.target != ''
    timeout-minutes: 120
    env:
      PIECE: ${{ inputs.target }}
    steps:
      - run: make overnight-piece PIECE="$PIECE"
"""
    assert check_dispatch("overnight.yml", good) == [], check_dispatch("overnight.yml", good)
    plain = "on:\n  workflow_dispatch:\n\njobs:\n  kernel:\n    steps:\n      - run: make os-bench\n"
    assert check_dispatch("soak.yml", plain) == [], "no inputs: the tier as it was"
    bad = {
        "a schedule beside the dispatch": good.replace("  workflow_dispatch:\n", "  schedule:\n    - cron: '0 3 * * *'\n  workflow_dispatch:\n"),
        "a push trigger": good.replace("\njobs:", "  push:\n    branches: [main]\n\njobs:"),
        "a workflow_call trigger that takes the same inputs": good.replace("  workflow_dispatch:\n", "  workflow_call:\n    inputs:\n      target:\n        type: string\n  workflow_dispatch:\n"),
        "an input indented into a trigger": good.replace("      chaos_seeds:\n", "  repository_dispatch:\n      chaos_seeds:\n"),
        "an input that is not a piece input": good.replace("      chaos_seeds:", "      cron:"),
        "an input of another type": good.replace("        type: string\n      chaos_seeds", "        type: choice\n      chaos_seeds"),
        "an input that is required": good.replace("        required: false\n        default: ''\n        type: string\n\n", "        required: true\n        default: ''\n        type: string\n\n"),
        "an input with a default": good.replace("        default: ''\n        type: string\n\njobs", "        default: '1..200'\n        type: string\n\njobs"),
        "a piece over two hours": good.replace("timeout-minutes: 120", "timeout-minutes: 300"),
        "a piece with no timeout": good.replace("    timeout-minutes: 120\n", ""),
        "a piece that runs whatever it is given": good.replace("make overnight-piece PIECE=\"$PIECE\"", "make \"$PIECE\""),
        "a piece that runs a smoke target too": good.replace("      - run: make overnight-piece", "      - run: make os-ktest-4\n      - run: make overnight-piece"),
        "an input in the script's text": good.replace("make overnight-piece PIECE=\"$PIECE\"", "make overnight-piece PIECE=${{ inputs.target }}"),
        "an input in a block script's text": good.replace("      - run: make overnight-piece PIECE=\"$PIECE\"", "      - run: |\n          echo ${{ inputs.chaos_seeds }}\n          make overnight-piece PIECE=\"$PIECE\""),
        "a piece job that runs on every dispatch": good.replace("    if: inputs.target != ''\n", ""),
        "a whole-tier job that also runs in a piece": good.replace("    if: inputs.target == ''\n", ""),
        "inputs with no piece job": good.split("  piece:")[0],
    }
    for what, text in bad.items():
        found = check_dispatch("overnight.yml", text)
        assert found, f"not refused: {what}"
        if os.environ.get("CHECK_DOCS_VERBOSE"):
            print(f"{what}: {found}")
    assert check_dispatch("soak.yml", good), "soak.yml takes `target` only"
    # the workflows in the tree pass
    for wf in ("soak.yml", "overnight.yml"):
        found = check_dispatch(wf, read(f".github/workflows/{wf}"))
        assert found == [], found
        assert check_suite_sources(wf, read(f".github/workflows/{wf}")) == [], check_suite_sources(wf, read(f".github/workflows/{wf}"))
    # a booting job without the suite's sources is refused: each job of overnight.yml with its fetch step taken out
    nightly = read(".github/workflows/overnight.yml")
    action = "uses: ./.github/actions/fetch-posixtest\n"
    assert nightly.count(action) == 2, "overnight.yml: the chaos and allocation-failure jobs use the fetch-posixtest action"
    for k, job in enumerate(("chaos", "allocfail")):
        at = [m.start() for m in re.finditer(re.escape(action), nightly)][k]
        found = check_suite_sources("overnight.yml", nightly[:at] + "run: true\n" + nightly[at + len(action):])
        assert len(found) == 1 and f"job {job} " in found[0], f"not refused: {job} without the sources: {found}"
    makefile = read("Makefile")
    assert check_pieces(makefile, make_rules(makefile)) == [], check_pieces(makefile, make_rules(makefile))
    assert "os-user" in make_rules(makefile)["os-ktest-window-neg"][0], "a target-specific variable is read as a rule"
    # a boot that needs the fetched sources has them, in the Makefile and in CI: the tree passes, and each of the two omissions is refused
    boot, ci = read("scripts/os_boot_test.py"), read(".github/workflows/ci.yml")
    assert check_suite_source_targets(makefile, boot, ci) == [], check_suite_source_targets(makefile, boot, ci)
    for what, mk, yml, needle in (
            ("a boot without the sources", makefile.replace("os-boot-test-smoke-f: suite-sources ", "os-boot-test-smoke-f: "), ci, "os-boot-test-smoke-f boots"),
            ("the sources after the build", makefile.replace("os-boot-test-smoke-f: suite-sources kernel-main", "os-boot-test-smoke-f: kernel-main suite-sources"), ci, "before `suite-sources`"),
            ("a CI job without the cache", makefile, ci.replace("uses: ./.github/actions/fetch-posixtest", "uses: ./nothing"), "job kernel-f runs")):
        assert (mk, yml) != (makefile, ci), what
        found = check_suite_source_targets(mk, boot, yml)
        assert any(needle in f for f in found), f"not refused: {what}: {found}"
    planted = makefile.replace("SOAK_PIECES := $(SOAK_TARGETS)", "SOAK_PIECES := os-ktest-4 $(SOAK_TARGETS)")
    assert any("outside its tier" in p for p in check_pieces(planted, make_rules(planted))), "a smoke target among the soak pieces"
    unchecked = makefile.replace('\tpython3 scripts/tier.py piece "$$PIECE" $(OVERNIGHT_TARGETS)\n', "")
    assert unchecked != makefile and any("must first check" in p for p in check_pieces(unchecked, make_rules(unchecked))), "a piece target without its check"
    pasted = makefile.replace('\tpython3 scripts/tier.py piece "$$PIECE" $(OVERNIGHT_TARGETS)\n', '\tpython3 scripts/tier.py piece "$(PIECE)" $(OVERNIGHT_TARGETS)\n')
    assert pasted != makefile and any("must first check" in p for p in check_pieces(pasted, make_rules(pasted))), "make's text pasted into the check"
    # the Miri shard rules (T283), on planted Makefiles and a planted soak.yml matrix
    rules = make_rules(makefile)
    assert check_miri_shards(makefile, rules) == [], check_miri_shards(makefile, rules)
    def miri_refused(text, what, needle):
        found = check_miri_shards(text, make_rules(text))
        assert text != makefile and any(needle in f for f in found), f"not refused: {what}: {found}"
    first = make_var(makefile, "MIRI_KSYS_1")[0]
    miri_refused(re.sub(rf"^(MIRI_KSYS_1 :?= .*?)\b{first}\b", r"\1", makefile, count=1, flags=re.M), "a ksys test file in no shard", "exactly one")
    miri_refused(makefile.replace("\tcargo +$(MIRI_TOOLCHAIN) miri test -p klock --target-dir target/miri\n", ""), "a crate no shard runs", "-p klock")
    miri_refused(makefile.replace("\tcargo +$(MIRI_TOOLCHAIN) miri test -p iommucore --doc --target-dir target/miri\n", ""), "iommucore's doc tests in no shard", "-p iommucore --doc")
    miri_refused(makefile.replace("SOAK_PIECES := $(SOAK_TARGETS) os-boot-test-main os-boot-test-rr os-boot-test-release $(MIRI_SHARDS)",
                                  "SOAK_PIECES := $(SOAK_TARGETS) os-boot-test-main os-boot-test-rr os-boot-test-release os-miri"), "the whole of Miri as one piece", "longer than a piece")
    real_soak = read(".github/workflows/soak.yml")
    m = re.search(r"^  miri:\n(?:(?!^  \S).*\n)*?\s+shard:\s*\[([^\]]*)\]", real_soak, re.M)
    assert m, "soak.yml's miri matrix"
    orig_read = read
    try:
        read = lambda path: real_soak.replace(m.group(1), m.group(1).rsplit(",", 1)[0]) if path.endswith("soak.yml") else orig_read(path)
        found = check_miri_shards(makefile, rules)
        assert any("`shard:` matrix" in f for f in found), f"not refused: a soak.yml matrix missing a shard: {found}"
    finally:
        read = orig_read
    # HR1: a raw preemption point with no row is refused; a call's own is not counted.
    assert window_problems({"a.rs": "    irq::window();\n"}, {}), "a planted raw window"
    assert window_problems({"a.rs": "    super::calls::slice_point();\n"}, {"a.rs": (2, "")}), "a count that moved"
    assert not window_problems({"a.rs": "    cx.window(); // irq::window()\n"}, {}), "a call's own window"
    # HR2: a take of a section with no row is refused; a definition is not one.
    assert take_problems({"a.rs": "    let s = ending_section();\n"}, {}), "a planted take"
    assert not take_problems({"a.rs": "fn take_section() {}\n"}, {}), "a definition"
    print(f"check_docs self-test passed ({len(bad)} planted workflows refused, the piece inputs accepted, 5 planted Miri shard faults refused)")
    return 0


def check_tiers():
    """The testing tiers (OD83, OD144, TESTING.md) are enforced mechanically, so they cannot drift back: the feature gate
    starts no emulator; the epic gate (`make check`, ci.yml) holds only tier 0 and 1 targets and stays inside its budget;
    every boot in ci.yml runs only for the epic gate; the commit hook runs no tests; every soak target is run by soak.yml."""
    out = []
    makefile = read("Makefile")
    feature = make_var(makefile, "FEATURE_TARGETS")
    smoke, soak = make_var(makefile, "SMOKE_TARGETS"), make_var(makefile, "SOAK_TARGETS")
    if not smoke or not soak or not feature:
        return ["Makefile: FEATURE_TARGETS, SMOKE_TARGETS or SOAK_TARGETS is missing"]
    rules = make_rules(makefile)
    for t in feature:
        if t not in smoke:
            out.append(f"Makefile: the feature target {t} is not in SMOKE_TARGETS (the epic gate includes the feature gate)")
        if boots(rules, t):
            out.append(f"Makefile: the feature target {t} starts QEMU; the feature gate only builds (TESTING.md, OD405)")
        if runs_tests(rules, t):
            out.append(f"Makefile: the feature target {t} runs a test; the feature gate only builds (TESTING.md, OD405)")
    if set(smoke) & set(soak):
        out.append(f"Makefile: targets in both tiers: {sorted(set(smoke) & set(soak))}")
    m = re.search(r"^check:\s*(.*)$", makefile, re.M)
    if not m or m.group(1).split() != ["smoke"]:
        out.append("Makefile: `check` must be exactly the smoke tier (`check: smoke`); everything else is `soak` / `check-all`")
    ci, soakyml = read(".github/workflows/ci.yml"), read(".github/workflows/soak.yml")
    allowed = set(smoke) | GATE_EXTRA
    # one job at a time: its make targets are smoke targets, and a job that boots runs only for the epic gate
    for job in re.split(r"^  (?=[a-z][\w-]*:\s*$)", ci.split("\njobs:\n", 1)[-1], flags=re.M):
        name = job.split(":", 1)[0].strip()
        targets = " ".join(re.findall(r"^\s*(?:- )?run: make (.*)$", job, re.M)).split()
        targets += re.findall(r"^\s+(?:[A-Z_]+=\S+ )*make ([a-z][\w-]*)", job, re.M)
        for t in targets:
            if t not in allowed and t not in rules:
                out.append(f"ci.yml: job {name} runs `make {t}`, which is not a target")
            elif t not in allowed and t not in ("os-interactive", "os-shell-image", "fetch-third-party"):
                out.append(f"ci.yml (the merge gate) runs `make {t}`, which is not a smoke target (TESTING.md)")
        # OD405: a job that is not limited to the epic gate builds only: its make targets are feature targets (or the clippy half
        # `lint-target`), and a step of it that runs a test is limited to the epic gate by its own `if:`.
        cond0 = re.search(r"^    if:\s*(.*)$", job, re.M)
        if name not in CI_CONSTANT_JOBS and not (cond0 and SMOKE_IF in cond0.group(1)):
            for t in targets:
                if t not in feature and t not in ("lint-target", "lint-host") and (t in rules or t in allowed) and runs_tests(rules, t):
                    out.append(f"ci.yml: job {name} runs `make {t}`, which runs tests, in the feature gate (its `if:` needs `{SMOKE_IF}`; OD405)")
            for step in re.split(r"^      - ", job, flags=re.M)[1:]:
                sif = re.search(r"^        if:\s*(.*)$", step, re.M)
                if TESTS_RE.search("\n".join(re.findall(r"run:\s*(.*)$", step, re.M))) and not (sif and SMOKE_IF.split("needs.changes.outputs.")[1] in sif.group(1)):
                    out.append(f"ci.yml: job {name} runs a test in the feature gate (the step's `if:` needs `{SMOKE_IF}`; OD405)")
        starts = any(boots(rules, t) for t in targets) or bool(BOOTS_RE.search(job))
        cond = re.search(r"^    if:\s*(.*)$", job, re.M)
        if starts and not (cond and SMOKE_IF in cond.group(1)):
            out.append(f"ci.yml: job {name} starts QEMU but is not limited to the epic gate (its `if:` needs `{SMOKE_IF}`)")
        tool = name == TOOL_BUILD_JOB
        if tool and (targets or starts or "mode: fill" not in job or re.search(r"^\s*(?:- )?run:", job, re.M)):
            out.append(f"ci.yml: job {name} is the tool-build job: it may only call the install action in `mode: fill` (no run step, no make, no boot)")
        if tool and not (cond and SMOKE_IF in cond.group(1)):
            out.append(f"ci.yml: the tool-build job {name} runs only for the epic gate (its `if:` needs `{SMOKE_IF}`)")
        budget = TOOL_BUILD_BUDGET_MINUTES if tool else JOB_BUDGET_MINUTES.get(name, GATE_BUDGET_MINUTES)
        for n in re.findall(r"timeout-minutes:\s*(\d+)", job):
            if int(n) > budget:
                out.append(f"ci.yml: job {name}'s timeout is {n} minutes; its budget is {budget} (TESTING.md, \"Budgets\")")
    for wf in ("ci.yml", "soak.yml", "overnight.yml"):
        out += check_ci_qemu(wf, read(f".github/workflows/{wf}"), rules)
    if "matrix:" in ci:
        out.append("ci.yml: the merge gate has a build matrix; that belongs in soak.yml")
    # the commit hook: format, docs check, alloc check (FA2), clippy; never a test or a boot
    try:
        hook = read("scripts/hooks/pre-commit")
    except FileNotFoundError:
        hook = None
        out.append("scripts/hooks/pre-commit is missing (TESTING.md: the commit hook)")
    if hook is not None:
        code = "\n".join(l for l in hook.splitlines() if not l.lstrip().startswith("#"))
        if re.search(r"cargo\s+(?:\S+\s+)*test|nextest|miri", code) or BOOTS_RE.search(code):
            out.append("scripts/hooks/pre-commit runs tests; the commit hook is format, docs check, alloc check and clippy only (TESTING.md)")
        for t in re.findall(r"make (?:-\w+ )*([a-z][\w-]*)", code):
            if t not in ("fmt-check", "docs-check", "alloc-check", "lint", "fmt"):
                out.append(f"scripts/hooks/pre-commit runs `make {t}`; the commit hook is format, docs check, alloc check and clippy only (TESTING.md)")
    for t in soak:
        names = SOAK_SPLIT.get(t, []) + [t]
        if not any(re.search(rf"(?<![\w-]){re.escape(n)}(?![\w-])", soakyml) for n in names):
            out.append(f"soak.yml does not run the soak target {t}")
    # tier 3 (KT6): the overnight targets are their own tier, run by overnight.yml, never by the gate or by soak
    night = make_var(makefile, "OVERNIGHT_TARGETS")
    if not os.path.exists(os.path.join(ROOT, ".github", "workflows", "overnight.yml")):
        out.append(".github/workflows/overnight.yml is missing (KT6)")
    else:
        nightyml = read(".github/workflows/overnight.yml")
        run_lines = " ".join(re.findall(r"^\s*(?:- )?run: make (.*)$", nightyml, re.M)).split()
        for t in night:
            if t not in run_lines:
                out.append(f"overnight.yml does not run the overnight target {t}")
            if t in smoke or t in soak:
                out.append(f"Makefile: the overnight target {t} is also in a lower tier")
            if re.search(rf"(?<![\w-]){re.escape(t)}(?![\w-])", ci) or re.search(rf"(?<![\w-]){re.escape(t)}(?![\w-])", soakyml):
                out.append(f"{t} is an overnight target: ci.yml and soak.yml must not run it")
        for name in ("soak.yml", "overnight.yml"):
            text = read(f".github/workflows/{name}")
            if re.search(r"^\s*schedule\s*:", text, re.M) or re.search(r"^\s*pull_request(_target)?\s*:", text, re.M) or re.search(r"^\s*push\s*:", text, re.M):
                out.append(f"{name}: a schedule, push or pull_request trigger is forbidden; the owner starts it by hand (OD142)")
            out += check_dispatch(name, text)
            out += check_suite_sources(name, text)
        out += check_pieces(makefile, rules)
        out += check_suite_source_targets(makefile, read("scripts/os_boot_test.py"), ci)
    if not os.path.exists(os.path.join(ROOT, "docs", "reference", "TESTING.md")):
        out.append("docs/reference/TESTING.md is missing")
    return out


# SFU1: a documentation-only pull request runs only `changes` and `docs` (TESTING.md, "The gates"), and the scan fails closed.
CI_CONSTANT_JOBS = ("changes", "docs")
FAIL_CLOSED = "needs.changes.result != 'success'"


_FC = "needs.changes.result != 'success'"
_O = "needs.changes.outputs."
_QS = "needs.qemu.result == 'success'"
# The only `if:` conditions a job of ci.yml may have (exact, so an inverted or `&&` form is refused): tier 0, the builds, the tool build, the boots.
CI_IFS = {
    f"${{{{ !cancelled() && ({_FC} || {_O}docs_only != 'true') }}}}",
    f"${{{{ !cancelled() && ({_FC} || ({_O}smoke == 'true' && {_O}docs_only != 'true')) }}}}",
    f"${{{{ !cancelled() && ({_FC} || {_O}os == 'true' || {_O}home == 'true') }}}}",
    f"${{{{ !cancelled() && ({_FC} || {_O}os == 'true') }}}}",
    f"${{{{ !cancelled() && ({_FC} || ({_O}smoke == 'true' && ({_O}os == 'true' || {_O}home == 'true'))) }}}}",
    f"${{{{ !cancelled() && {_QS} && ({_FC} || ({_O}smoke == 'true' && {_O}os == 'true')) }}}}",
    f"${{{{ !cancelled() && {_QS} && ({_FC} || ({_O}smoke == 'true' && ({_O}os == 'true' || {_O}home == 'true'))) }}}}",
    f"${{{{ !cancelled() && {_QS} && ({_FC} || ({_O}smoke == 'true' && {_O}os == 'true' && github.event_name == 'pull_request')) }}}}",
}


def ci_jobs(text):
    return {j.split(":", 1)[0].strip(): j for j in re.split(r"^  (?=[a-z][\w-]*:\s*$)", text.split("\njobs:\n", 1)[-1], flags=re.M)[1:]}


def ci_changes_problems(ci):
    """The rules that keep the documentation-only skip safe: every job of ci.yml but `changes` and `docs` needs `changes` and runs when
    it did not succeed (a skipped job counts as passed, and so does a job whose need failed, so a broken scan must run everything);
    `docs` runs always; `changes` is scripts/ci_changes.py."""
    out = []
    jobs = ci_jobs(ci)
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import ci_changes
    push = yaml_block("\n".join(yaml_block(ci, "on", 0) or []), "push", 2) or []
    listed = [m.group(1) for l in push if (m := re.fullmatch(r" {6}- '([^']*)'", l))]
    wanted = ci_changes.push_paths(ci_changes.scan_readers())
    if listed != wanted or any(k not in ("branches", "paths") for k in keys_at(push, 4)):
        out.append(f"ci.yml: the push trigger's `paths` must be exactly {wanted} (push_paths in scripts/ci_changes.py): another list can leave a push to main that changes code untested (SFU1)")
    for name in CI_CONSTANT_JOBS:
        if name not in jobs:
            out.append(f"ci.yml: the job `{name}` is missing (SFU1)")
    for name, job in jobs.items():
        if name in CI_CONSTANT_JOBS:
            continue
        needs = re.search(r"^    needs:\s*(.*)$", job, re.M)
        cond = re.search(r"^    if:\s*(.*)$", job, re.M)
        if not needs or not re.search(r"(?<![\w-])changes(?![\w-])", needs.group(1)):
            out.append(f"ci.yml: job {name} does not need `changes`: a documentation-only change would run it (SFU1)")
        if not cond:
            out.append(f"ci.yml: job {name} has no `if:` (it must skip a documentation-only change, and run when `changes` fails; SFU1)")
            continue
        c = cond.group(1)
        if FAIL_CLOSED not in c or "!cancelled()" not in c:
            out.append(f"ci.yml: job {name}'s `if:` must be `!cancelled() && ({FAIL_CLOSED} || ...)`: a failed scan must run it (SFU1)")
        if c.strip() not in CI_IFS:
            out.append(f"ci.yml: job {name}'s `if:` is not one of the exact conditions (CI_IFS in check_docs.py): a wrong one skips a job that must run (SFU1)")
        if not re.search(r"needs\.changes\.outputs\.(docs_only|smoke|os|home)", c):
            out.append(f"ci.yml: job {name}'s `if:` does not test what `changes` found (SFU1)")
        if name != TOOL_BUILD_JOB and re.search(r"needs:.*\bqemu\b", job) and "needs.qemu.result == 'success'" not in c:
            out.append(f"ci.yml: job {name} needs `qemu` but its `if:` does not require `needs.qemu.result == 'success'` (!cancelled() would run it after a failed tool build)")
    # FA0: the strict alloc check runs on every pull request that changes code, in `host`, unconditionally (the `docs` job has no cargo registry)
    h = jobs.get("host", "")
    # (comment lines out first; the step is exactly its name and its run line, so no `if:`, shell or other key can disarm it)
    live = "\n".join(l for l in h.splitlines() if l.strip() and not l.lstrip().startswith("#"))
    steps = [[l.strip() for l in s.splitlines()] for s in re.split(r"^      - ", live, flags=re.M)[1:]]
    strict = [s for s in steps if len(s) == 2 and s[0].startswith("name: ") and s[1] == "run: make alloc-check-strict"]
    hif = re.search(r"^    if:\s*(.*)$", h, re.M)
    if (not strict or re.search(r"^    continue-on-error", h, re.M)
            or not hif or hif.group(1).strip() != f"${{{{ !cancelled() && ({_FC} || {_O}docs_only != 'true') }}}}"):
        out.append("ci.yml: the `host` job must run `make alloc-check-strict` in a step with no `if:` of its own, on every pull request that changes code (FA0)")
    d = jobs.get("docs", "")
    if d and (re.search(r"^    if:", d, re.M) or re.search(r"^    needs:", d, re.M)):
        out.append("ci.yml: the `docs` job must never skip: no `if:` and no `needs:` (SFU1)")
    for cmd in ("scripts/check_docs.py", "scripts/work.py check"):
        if d and cmd not in d:
            out.append(f"ci.yml: the `docs` job does not run `{cmd}` (SFU1)")
    for name in CI_CONSTANT_JOBS:
        if re.search(r"\|\|\s*true|continue-on-error", jobs.get(name, "")):
            out.append(f"ci.yml: the `{name}` job must not swallow a failure (`|| true`, continue-on-error; SFU1)")
    if d and "fetch-depth: 0" not in d:
        out.append("ci.yml: the `docs` job needs `fetch-depth: 0` (the append-only check of docs/records compares with origin/main; SFU1)")
    if d and re.search(r"cargo|rustup|rust-cache", d):
        out.append("ci.yml: the `docs` job is Python only (no Rust toolchain; SFU1)")
    c = jobs.get("changes", "")
    if c and ("scripts/ci_changes.py" not in c or "docs_only" not in c):
        out.append("ci.yml: the `changes` job must run scripts/ci_changes.py and export `docs_only` (SFU1)")
    for name, job in jobs.items():
        if name != "docs" and re.search(r"run:.*scripts/check_docs\.py", job):
            out.append(f"ci.yml: job {name} runs the docs check; only the `docs` job does (it is skipped nowhere; SFU1)")
    return out


def ci_changes_allowlist_problems():
    """The allow-list itself never admits what code builds or reads (the self-test of scripts/ci_changes.py has the table)."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import ci_changes
    out = []
    readers = ci_changes.scan_readers()
    never = [".github/workflows/ci.yml", ".github/x.md", "scripts/a.py", "scripts/a.md", "Makefile", "Cargo.toml", "kcore/Cargo.toml",
             "Cargo.lock", "a.rs", "a.c", "a.S", "a.tsv", "docs/a.txt", "docs/a.tsv", "docs/a.rs", "work/a.toml"] + sorted(readers)
    for p in never:
        if ci_changes.docs_only([p], readers):
            out.append(f"scripts/ci_changes.py: {p} is admitted as documentation-only; code builds or reads it (SFU1)")
    if "docs/reference/SYSCALLS.md" not in readers and "SYSCALLS.md" in read("kcore/tests/usercopy_status.rs"):
        out.append("scripts/ci_changes.py: the source scan does not find that kcore/tests/usercopy_status.rs reads docs/reference/SYSCALLS.md (SFU1)")
    if ci_changes.docs_only([], readers):
        out.append("scripts/ci_changes.py: an empty change is admitted as documentation-only (the scan must fail closed; SFU1)")
    for name in sorted(ci_changes.DOCS_CHECK_SCRIPTS - {"scripts/check_docs.py", "scripts/ci_changes.py"}):
        if name not in read("Makefile") and not os.path.exists(os.path.join(ROOT, name)):
            out.append(f"scripts/ci_changes.py: DOCS_CHECK_SCRIPTS names {name}, which does not exist")
    ci = read(".github/workflows/ci.yml")
    for name, job in ci_jobs(ci).items():
        for sc in ci_changes.DOCS_CHECK_SCRIPTS - {"scripts/check_docs.py", "scripts/ci_changes.py", "scripts/work.py"}:
            if name != "docs" and sc in job:
                out.append(f"ci.yml: job {name} runs {sc}, which ci_changes.py treats as run only by the docs check (SFU1)")
    return out


# FA0: what `alloc-check-strict` runs, exactly: without `--strict`, or with make told to ignore a failure, the gate would stay green on an unverified crate.
ALLOC_STRICT_RECIPE = "\tcargo fetch --locked\n\tpython3 -I scripts/alloc_check.py --strict\n"


def alloc_strict_problems(makefile):
    if make_rules(makefile).get("alloc-check-strict", ([], ""))[1] != ALLOC_STRICT_RECIPE or "alloc-check-strict" not in make_var(makefile, "FEATURE_TARGETS"):
        return ["Makefile: `alloc-check-strict` must be a feature target whose recipe is exactly `cargo fetch --locked` then `alloc_check.py --strict` (FA0)"]
    return []


def ci_changes_self_test():
    """Plant each failure in a copy of ci.yml: the rules refuse it. Then the script's own self-test."""
    ci = read(".github/workflows/ci.yml")
    jobs = ci_jobs(ci)
    plants = {}  # what -> (text, a substring of the problem it must raise)
    host = jobs["host"]
    def plant(what, old, new_, want, text=None):
        plants[what] = (ci.replace(old, new_) if text is None else text, want)
    plant("a tier-0 job without `needs: changes`", host, host.replace("    needs: changes\n", "", 1), "does not need `changes`")
    plant("a tier-0 job that does not run when `changes` fails", host, host.replace(f"{FAIL_CLOSED} || ", ""), "must be `!cancelled()")
    plant("a tier-0 job without !cancelled()", host, host.replace("!cancelled() && ", ""), "must be `!cancelled()")
    plant("a tier-0 job without an `if:`", host, re.sub(r"^    if:.*\n", "", host, flags=re.M), "has no `if:`")
    plant("a tier-0 job that never runs when the scan succeeds", host, host.replace(f"{FAIL_CLOSED} || ", f"{FAIL_CLOSED} && "), "exact conditions")
    plant("a tier-0 job with the polarity inverted", host, host.replace("docs_only != 'true'", "docs_only == 'true'"), "exact conditions")
    plant("a tier-0 job whose `if:` tests nothing `changes` found", host, re.sub(r"^    if:.*$", "    if: ${{ !cancelled() && needs.changes.result != 'success' }}", host, flags=re.M), "does not test what `changes` found")
    k = jobs["kernel"]
    plant("a boot job that does not require the tool build", k, k.replace("needs.qemu.result == 'success' && ", ""), "needs.qemu.result")
    plant("a job that does not need `changes`", jobs["build"], jobs["build"].replace("needs: changes", "needs: qemu"), "does not need `changes`")
    dj = jobs["docs"]
    plant("a `docs` job with an `if:`", dj, dj.replace("    runs-on", "    if: ${{ always() }}\n    runs-on", 1), "must never skip")
    plant("a `docs` job that needs `changes`", dj, dj.replace("    runs-on", "    needs: changes\n    runs-on", 1), "must never skip")
    plant("a `docs` job that skips work.py check", dj, dj.replace("work.py check", "work.py ready"), "work.py check")
    plant("a `docs` job that skips the docs check", dj, dj.replace("scripts/check_docs.py", "scripts/x.py"), "scripts/check_docs.py")
    plant("a `docs` job with a toolchain", dj, dj + "      - run: cargo fmt\n", "Python only")
    plant("a `docs` job that swallows a failure", dj, dj.replace("check_docs.py\n", "check_docs.py || true\n", 1), "swallow a failure")
    plant("a shallow `docs` checkout", dj, dj.replace("fetch-depth: 0", "fetch-depth: 1"), "fetch-depth: 0")
    plant("the docs check run in `host` too", host, host + "      - run: python3 scripts/check_docs.py\n", "runs the docs check")
    ch = jobs["changes"]
    strict = "      - name: The alloc check, strict (third-party sources verified)\n        run: make alloc-check-strict\n"
    plant("a `host` job without the strict alloc check", strict, "", "alloc-check-strict")
    plant("a strict alloc check run only in the epic gate", strict, strict.replace("        run:", f"        if: ${{{{ {SMOKE_IF} }}}}\n        run:"), "alloc-check-strict")
    plant("a strict alloc check that swallows a failure", strict, strict.replace("strict\n", "strict || true\n"), "alloc-check-strict")
    plant("a strict alloc check commented out", strict, "".join("      #" + l[6:] + "\n" for l in strict.splitlines()), "alloc-check-strict")
    plant("a strict alloc check that is only a comment", strict, strict.replace("run: make", "run: 'true'  # make"), "alloc-check-strict")
    plant("a strict alloc check switched off by its first key", strict, strict.replace("- name:", "- if: false\n        name:"), "alloc-check-strict")
    makefile = read("Makefile")
    if alloc_strict_problems(makefile):
        raise SystemExit("the Makefile fails the FA0 rule: " + "; ".join(alloc_strict_problems(makefile)))
    for what, old, new_ in (("no `--strict`", "alloc_check.py --strict", "alloc_check.py"), ("an ignored failure", "\tpython3 -I scripts/alloc_check.py --strict", "\t-python3 -I scripts/alloc_check.py --strict"),
                            ("no feature target", " alloc-check-strict lint", " lint")):
        if makefile.count(old) != 1 or not alloc_strict_problems(makefile.replace(old, new_)):
            raise SystemExit(f"self-test: the FA0 rule does not refuse {what}")
    plant("a `changes` job that does not run the script", ch, ch.replace("scripts/ci_changes.py", "true"), "must run scripts/ci_changes.py")
    plant("a `changes` job that does not export `docs_only`", ch, ch.replace("docs_only", "doc_only"), "export `docs_only`")
    plant("no `docs` job", dj, "", "`docs` is missing")
    plant("a push filter that drops a Markdown file code reads", "      - 'docs/reference/SYSCALLS.md'\n", "", "push trigger")
    plant("a push filter that ignores code", "      - '!home/*.md'\n", "      - '!home/*.md'\n      - '!kernel/**'\n", "push trigger")
    plant("a push trigger with `paths-ignore`", "    paths:\n", "    paths-ignore:\n", "push trigger")
    if ci_changes_problems(ci):
        raise SystemExit("ci.yml fails its own SFU1 rules: " + "; ".join(ci_changes_problems(ci)))
    for what, (text, want) in plants.items():
        got = ci_changes_problems(text)
        if text == ci or not any(want in g for g in got):
            raise SystemExit(f"self-test: the SFU1 rules do not refuse {what} (wanted {want!r}, got {got})")
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import ci_changes
    if ci_changes.self_test():
        raise SystemExit("scripts/ci_changes.py --self-test fails")
    # the allow-list guard on a planted allow-list: one that admits a workflow, a script, a toml, or a file a test reads
    saved = (ci_changes.md_candidate, ci_changes.scan_readers)
    try:
        for what, cand in {"a workflow": lambda p: p.endswith(".yml") or p.endswith(".md"), "a script": lambda p: p.startswith("scripts/") or p.endswith(".md"),
                           "a toml": lambda p: p.endswith(".toml") or p.endswith(".md"), "the Makefile": lambda p: p == "Makefile" or p.endswith(".md"),
                           "any path": lambda p: True}.items():
            ci_changes.md_candidate = cand
            if not ci_changes_allowlist_problems():
                raise SystemExit(f"self-test: the allow-list guard accepts an allow-list that admits {what}")
        ci_changes.md_candidate, ci_changes.scan_readers = saved[0], lambda: set()
        if not ci_changes_allowlist_problems():
            raise SystemExit("self-test: the allow-list guard accepts a scan that finds no reader of a Markdown file")
    finally:
        ci_changes.md_candidate, ci_changes.scan_readers = saved
    if ci_changes_allowlist_problems():
        raise SystemExit("the real allow-list fails its own guard: " + "; ".join(ci_changes_allowlist_problems()))
    return len(plants) + 6


LIVING = ["CLAUDE.md", "README.md", "docs/README.md", "docs/specs", "docs/reference", "work", "home"]
RETIRED = {"ROADMAP.md": "work/ (open items) or docs/records/roadmap-2026-11-18.md (history)",
           "TIDY-UP.md": "work/ (tidy items) or docs/records/done.md (closed ones)"}
# Words that say how far the build has got. A spec describes the end state (owner, 2026-11-18): progress belongs in work/.
# ("the command is not started" says what the shell does, not how far the work is: SHELL-SPEC, amendment 2026-12-30 (second).)
PROGRESS = re.compile(r"(?i)\b(nothing (here )?is built|nothing in it is built|not built yet|not yet built|is not built|are not built|"
                      r"(?<!command is )not started|built on 20\d\d|built in step|steps? \d+(?: (?:to|and) \d+)? (?:is|are) (?:built|done)|"
                      r"\bas built\b|^status:)", re.M)


# C5 (INVARIANTS.md): atomics live only in `kcore::sync` and a small audited layer. The kernel crates are scanned for atomic types; a
# file may mention them at most as often as recorded here, with the reason (the layer the file belongs to). A new atomic in a
# file that is not listed, or one more than recorded, fails the docs check: add it to the audited layer, or raise the count here
# with a reason a reviewer can judge.
ATOMICS = {
    "kcore/src/aread.rs": (42, "AVR2, INVARIANTS AR1: the read request's state word (`Word`: REGISTERED, STEPPING, COMPLETE and the CLOSED mark, changed by compare-and-swap, `SeqCst`: the hand-over between the stepper, the ender and the closer is this word's, not a lock's; modelled in `kcore/tests/aread_loom.rs` under loom and shuttle, with a negative control for each of its three moves), the record's own fields that the stepper writes and the closer or the result reads under the word's order (the cursor, the outcome, the object and pager ids, the counted flag, the link of the step queue (`qnext`: written and read by the one thread that owns the request's step), the buffer's bytes, `Relaxed`, ordered by the word's `Release` store at COMPLETE and its `Acquire` load), and the boot tests' counters (`stats`, `Relaxed`, `debug_stat` 410: statistics nothing decides on)"),
    "klock/src/waitlist.rs": (2, "AVR2: the count of the pager index's field reads and writes (`INDEX_VISITS`, only with the feature `count-visits`, which only the host tests turn on: `ksys/tests/aread_steps.rs`' step counts; a statistic nothing decides on)"),
    "kcore/src/vmofam.rs": (3, "VID1, OD415: the VMO uid source's shared counter as the host sees it (`UidCounter`, one `AtomicU64`, `Relaxed` `fetch_add` a block: the only property is that no two takers get one block) and the `UidCursor::take` parameter that names the kernel's `VMO_UIDS` the same way; the host stores' own `Vmos::host_uids` is in `aspace.rs`"),
    "kcore/src/commit.rs": (35, "LGS2, OD313, OD341: the machine's commit counter: the limit's two parts, `charged`, `stocked`, the refusals summing, the fills under way and each hart's merges under way (a `SeqCst` pair, through the `Harts` trait's `merging` words), the drains under way (marked from before a cell is taken to after its stock is back: the Opus re-review), the moves under way and ended (a sequence lock: `moving` read before `gen`), the mark of a reading of the pressure input given up for a move (a `SeqCst` pair with `moving`: the Fable review), and the host's cells; every read-modify-write a compare-and-swap or `fetch_add`/`fetch_sub`, the lowering and recheck pairs with `SeqCst` fences (module comment; `tests/commit_counter_model.rs`, `tests/commit_concurrency.rs`)"),
    "kcore/src/swapmap.rs": (31, "LGS2, OD341; KLIM7, OD407 (7): the swap areas' slot maps: each place's state word (`gen`, `id`, present, alive, uses: every map access holds a use taken by a compare-and-swap that names the area's id and generation), its slot count, scope, payer, charged bytes and hint, the leaf bitmap words (claimed by a compare-and-swap, freed by `fetch_and`) and the summary tree's (a bit cleared by `fetch_and` and set by `fetch_or`, with a look back after the clear), the retired token of a place (one `swap` by the one reaper) and the count of tokens, and the lost count; the host store's maps behind a `std` mutex and its count of words looked up (module comment)"),
    "kcore/src/kslots.rs": (14, "MLK4, OD349: the admission of kernel stacks (`Admission`): per kind (user thread, kernel thread) the number out and the cap, each change a compare-and-swap (an admit refuses at the cap, a release saturates at zero, `AcqRel`), so a thread's creation and the reap of its stack take no lock; the caps are set once by `kstack::init` before any thread has a stack"),
    "kcore/src/heapacct.rs": (12, "LGS2, OD341: the heap's account as atomics (`AtomicHeapAccount`): the headroom word (ordinary low, promised high: each change one compare-and-swap), what was drawn and the most drawn (`fetch_add`, a compare-and-swap to undraw, `fetch_max`), and the count of changes of what was drawn (`fetch_add` after each, so a settle tells a change from a value that came back: the Fable review); `tests/heapacct_model.rs`, `tests/heapacct_concurrency.rs`"),
    "kcore/src/machine.rs": (18, "LGS2, OD341: the machine's books beside the commit: `kernel_frames`, `io_frames`, the kernel's own accounts, the stack slots' frames and their unpaid part, the grant (each changed inside the caller's lock or inside one move of the commit's, read by the audit with the moves waited out); DL4: the most memory ever committed (a high-water mark for one boot line, only raised, decides nothing)"),
    "kcore/src/ledger.rs": (42, "LGS1, OD313, OD340: the job ledger's counters and per-hart stock (the kernel's ledger since LGS3): each record's head (`live` flag, parent, versioned `over` mark word `gen << 1 | bit` whose clear is a compare-and-swap against the word it read, limits) and counts (counters, `held` count of the cells below it) on lines of their own (a charge adds by a compare-and-swap that refuses past the limit, `AcqRel`, and `SeqCst` for `processes`; a credit subtracts, stopping at 0; the record is published with `Release` after its fields), each hart's cells in lines of its own (one word: job, resource, amount and a busy bit; filled only by the hart, emptied by any hart through busy, credit, empty, all `SeqCst`; a death waits out a busy cell naming its job), the hart's eviction cursor and walk count (its own, `Relaxed`) and the ledger's count of `over` records (`SeqCst` with `SeqCst` fences, the store-load pair of a lowering's mark and drain with a stock fill's recheck); modelled under loom and shuttle in `kcore/tests/ledger_concurrency.rs` with the negative controls `fault-ledger-check-then-add`, `fault-ledger-take-store`, `fault-ledger-take-no-busy`, `fault-ledger-no-recheck`, `fault-ledger-clear-unversioned` and `fault-ledger-charge-no-remark`; a charge that added to a stocked counter fences and looks at the limit again, and marks the record if a lowering raced it; LGS3, OD342: the stock lines as a fixed array made at compile time for the kernel's per-hart records (the same cells), and each stock's count of charges made on its hart (`charges`: bumped by its own hart, `Relaxed`, read by the same hart's page fault section, T311); OD515: each stock's hint table (`hint`: where the hart last found a cell; `Relaxed` loads and stores by its own hart, and by the model checks; it decides nothing: a hinted cell is believed only if its own word names the job and resource)"),
    "kcore/src/job.rs": (34, "LGS3, OD342: a job record's hot fields, read with no lock: its uses (`uses`, compare-and-swap up while positive, `AcqRel`; the last release frees the record), its deny mask, region limit, NONPAGED flag and packed scheduling limits (each stored under the job's own lock with `Release`, reset with no lock by `free_record` once the last use is gone and nothing reaches the record, read with `Acquire` by the policy, region and NONPAGED walks and the scheduler), and its depth (`Hot::depth`, stored once at the creation, `Release`, read with `Acquire` by the walks up and the depth cap); KLIM1, KLIM13: the unlink stack (`Tree::unlink`, a `u64` of a pop count and the first slot of a Treiber stack of dead slots linked through `Hot::unlink_next`; pushed by any hart in `free_record` with a compare-and-swap that keeps the count (`Release`); popped one slot at a time by any number of consumers, the collector and refused creating calls, by a compare-and-swap that raises the count (`AcqRel`) after a `Relaxed` read of the first slot's link, so a delayed pop whose slot was taken and pushed again fails on the count: no ABA; read by `unlinks_pending` with one `Acquire` load) and each dead slot's parent (`Hot::unlink_parent`, stored before the push, read by the consumer after its pop); the live count of the table (`fetch_add` and `fetch_sub`, `AcqRel`); T388: `THREAD_STATE_BYTES`, one `AtomicU64` (the register state each thread is charged with, `Relaxed`: stored once at boot by the boot hart before any user thread exists, read by every charge and credit of a thread)"),
    "kcore/src/jobhead.rs": (43, "KLIM12: the heads' diagnostic count of the job slots walks looked at (`looks`, one `AtomicU64`, `Relaxed`, added to once a step and read by the host tests; it orders nothing); KLIM11: the index of the jobs whose list of memory-pressure objects or of pagers is not empty: each head's `listed` byte (bit 0 pressure objects, bit 1 pagers; set `Release` and cleared `AcqRel` only under the job's own lock, in the take that makes the list not empty or empty) and the heads' exact counts (jobs listed per chunk of 64 slots, `AtomicU8`, and per word of 64 chunks, `AtomicU32`, per kind; sized for the directory's capacity at boot; `fetch_add` after the byte is set and `fetch_sub` after it is cleared, `AcqRel`, so a count is never below the bytes set whose lister has returned); a walk only reads them `Acquire` with no lock and acts on what it reads under the job's lock, and writes nothing, so any number may run at once; modelled under loom in `kcore/tests/job_listed_index.rs` with the negative control `fault-listed-stays`; KLIM10: the stack of jobs whose exception channel's user end closed: each head's `closed_link` (0 not queued, 1 queued and last, `n + 2` queued with slot `n` next: a compare-and-swap from 0 queues once and takes the claimant's release store of 0, `AcqRel`) and the heads' `closed` word (the first job, a release compare-and-swap push of a job whose next word was stored before, one acquire swap by a reaper that takes the whole list, so there is no pop and no ABA); a reaper reads a job's next word, stores 0 and only then looks at the job's end under its `OBJ`, so a close refused while the job was queued is seen by that look; modelled under loom in `kcore/tests/job_closed_stack.rs` with the negative controls `fault-closed-relaxed` and `fault-closed-clear-late` (which has one more word, `late`); OLF4, P25: `installing`, the count of job channel installs under way (raised before a head's serial is set, lowered after it is cleared, `AcqRel`; a spawn that reads 0 and no channel skips the walk of its ancestors), the serial itself being in `exc_state` above the channel bit, written under the job object's `OBJ` and read `Acquire` under the spawning process's `PROC`; OLF1: a head's kill mark (`killed_at`, `kill_code`) and the heads' kill count (`kills`): `job_kill` writes them under the ledger's lock and bumps the count, a `process_create` reads the count before its charge and again after its publish with no lock (`SeqCst`), and the code with `Release`/`Acquire` behind the mark (job_members `a_kill_marks_the_jobs_below_it_for_the_creations_that_overlapped`); JBO2, OD339: the exception channel mirror, `exc_state` bit 0 per head and the `with_channel` count, written only in the take of the job object's `OBJ` that changes its end (so its writers are serialised), the count raised before the bit is set and lowered after it is cleared, `AcqRel`; read with no lock as a hint only (the end itself is read under the object's `OBJ`). JBO1, OD336: a job's head: its object's name (index word and generation, written under the ledger's lock with `Release`, read with no lock with `Acquire` only by a holder that keeps the object alive), its parent (written in `Jobs::create` before the record is reachable) and `direct`, the count of its processes and live child job objects (compare-and-swap up while positive, a counted reference taken before the 0 -> 1 add, `AcqRel`); modelled under loom and shuttle in `kcore/tests/job_head_concurrency.rs` with the negative control `fault-jobhead-unretained`; LGS3, OD342: `np_shown`, the NO_PROCESSES value the job object last showed (true at creation; read with no lock, `SeqCst`, to skip a level whose flag would not change; set `SeqCst` under the job object's `OBJ` with the flag, then the process count is read again and the level redone if it moved: both sides store then load); modelled under loom in `kcore/tests/no_processes_concurrency.rs` with the negative control `fault-np-no-reread`"),
    "kernel/src/deferred.rs": (30, "AVR6, OD417: the starved unit's count of lifts its finders raised (`STARVED_LIFTS`: `fetch_add` by a finder before it queues the unit, swapped to zero by the unit, which lowers once per lift; `AcqRel`) and its once-only item's queued flag (`klock::workq`'s); ODV1, OD337 (2), OD402: the `BOOSTS` counter (`Relaxed`, `debug_stat` 364), the starvation bound's `since` (the queue's first unserved time, `AcqRel`) and `boosted` flag (`AcqRel` swaps: the tick raises, the worker lowers), the `PROGRESS` flag (set by the unit, swapped down by the worker at the end of a batch: `SeqCst`), the deferred-work workers' counters (items queued and run, completion waits: `Relaxed`, read by `debug_stat` 360 to 363), their thread ids (stored once at boot with `Release`, read with `Acquire`), the `busy` flag (a worker sets it before it takes its queue and clears it after the batch, `SeqCst`, read by the idle check of `debug_stat` 363) and the completion count (`fetch_add` `SeqCst`, read before a caller looks at what it waits for), the count of ended vector moves (`moves`, the same orderings, passed by reference to the sleep the two waits share); the queue, the lift and the waiting lists are `klock::workq`'s and `kcore::deferred`'s (modelled); HR1: `CLOSE_SECTION`, the memory worker's own section for a queued pager close: stored at boot and after each close (`Release`), swapped out by the one item that runs (`Acquire`)"),
    "kcore/src/deferred.rs": (16, "ODV2 review: `Wants`, a word per source for the file asked, over a `PendingSet`, stored before the set and loaded after the take; ODV1, OD337 (2): the once-only state of an item (`try_queue`, `begin_run`: swaps, `AcqRel`), a hart's owed-kick word (`KickWord`: `fetch_or` `Release`, swap `Acquire`), the lift of a worker thread (`Lift`: one word `(waiters << 8) | priority`, compare-and-swap loops and a `SeqCst` fence in `apply`, so a raise and a lower on two harts never leave the priority behind), and the vector retire's pending set (`PendingSet`: bit words set by `fetch_or`, taken by `fetch_and`); modelled under loom and shuttle in `kcore/tests/deferred_model.rs` with the negative controls `fault-deferred-look-first`, `fault-deferred-kick-lost`, `fault-lift-plain-store` and `fault-help-try-running`"),
    "klock/src/workq.rs": (25, "OLF3: the hook behind a process record's teardown item (`TEARDOWN_HOOK`, a function pointer stored once at boot with `Release` and read by the item's run with `Acquire`); ODV1, OD337 (2): the lock-free work queue: an intrusive stack of items (the head is one word moved by compare-and-swap, `SeqCst`; an item's link and run state, `Relaxed` and swaps), the batch a worker takes whole (`swap`, `SeqCst`) and reverses into push order, and the completion list of the callers waiting for a worker (a node's `woken` flag stored `Release` after its fields are copied, read `Acquire` by its owner, which may leave only then); modelled under loom and shuttle in `klock/tests/workq.rs`, run under Miri, with the negative controls `fault-workq-idle-after-run` and `fault-workq-no-guard`"),
    "kernel/src/user_tests.rs": (18, "boot tests only: the auditing threads of `the_frame_ledger_is_exact_while_the_boot_loader_builds_a_program`: their thread ids and their asks, one audit and end (`Release` by the asker, `Acquire` by the reader), its counts of the loader's points and of the audits made, broken and unread (`Relaxed`, read after the thread is joined), the negative control's `AUDITING` flag (`fault-loader-irq-on`: `Release` by the test, `Acquire` by the loader), and the import"),
    "kernel/src/user/calls.rs": (10, "NR3, test kernels only (`debug_stat` 423 to 425): the suite's pause of a `pager_supply` after its first batch, so that the order a holder of the destination comes in is certain: the thread to pause (`SUPPLY_PAUSE`, one store by the armer, one by the paused thread itself), the supplies paused since boot (`SUPPLY_PAUSED`, a count the test reads) the waits entered and the supplies a kill ended in one (`SUPPLY_WAITS`, `SUPPLY_KILLED`, `fetch_add`, read by the test as positive controls) and the release (`SUPPLY_GO`, one store by the test, one swap by the paused thread); `SeqCst`, no lock, no decision of the system rests on them"),
    "kernel/src/user/pagers.rs": (2, "AVR1: `REAPS`, the count of reaps of dead pagers' waiters a payer made (`Relaxed` `fetch_add`, `debug_stat` 397: a statistic nothing decides on; the suite's `a_dead_pagers_waiters_are_answered_at_its_close` reads it around one close)"),
    "kernel/src/user/hot.rs": (10, "OSP4 part 3: the hot calls' empty timer set (`HOT_TIMERS`: a pointer stored once at boot with `Release`, read with `Acquire`) and the hot `channel_call` numbers (`HOT_CALLS`: a counter, `fetch_add` `Relaxed`, its own range with the top bit set; only uniqueness matters, DC1); the statistics `FALLBACKS` and `FULL_TAILS` (`debug_stat` 339 and 341: counters, `Relaxed`, read by a test); and the `Ordering` import's use; HR2, debug builds only: the `debug_stat` 461 test knob (`LOSE_BUFS_OF`, the thread it is armed for, and `BUFS_LOST`, its count; `Relaxed`: they decide nothing outside a test)"),
    "kernel/src/vmofam.rs": (69, "OMM4: the notice queue's own hint word (`NOTICE_HINT`, in `kcore::aspace::NOTICE_PENDING`'s place, raised and lowered as the other hints) and the count of the drain's units begun (`DRAIN_UNITS`, `Relaxed`, `debug_stat` 377, a statistic); OMM2: a family cell's head of its list of fence sleepers (`fence_first`), read and written only under the family's lock (`Session::fence_sleepers`), `Relaxed`, atomics so that the cell stays `Sync`; MLK3, OD347, OD348: the flag that a scrub has work for an idle hart (`SCRUB_DUE`, `Release`, read by the idle loop); the queues' hint words (`kcore::aspace::DRAIN_PENDING`, `NOTICE_PENDING`, `kcore::reclaim::RECLAIM_PENDING`, `kcore::swap::SWAP_PENDING`: raised with `SeqCst` after a push and lowered by the consumer, which looks at the queue again after lowering, so a push is never left with its hint down), the pointer to the families' table (`TABLE`, stored once at boot with `Release`) and the kernel family's cell address (`KERNEL`), the count of families (`FAMILIES`), VID1: the counter VMO uids are taken from in blocks (`VMO_UIDS`, `Relaxed`: one `fetch_add` a block, whose only property is that no two harts get one block; each hart's cursor is its own `percpu` cell, not an atomic), the count of dead places on the queues (`DEAD_PLACES`, claimed by the next drain step, which gives the dead families' places back), the exact count of pager needs the threads hold (`NEEDS_HELD`, `AcqRel`: the one load after every call that says none is) and the drains in flight (`DRAINS_IN_FLIGHT`); each VMO family cell's counts published for the ledger audit at a section's end with FRAME held (frames, charged, DMA, live; OD228: the index bytes promised and not built, published with JOBS held, and their total over families, read by the heap at the section's end and by debug_stat 259) and its count of lock waits (debug_stat 248); the cell's pins, queue flags and dead bit are `klock::famtab::Hdr`'s (modelled there); the count of family cells on the heap (debug_stat 250); the totals over families: the DMA pages, the DMA backstop, the frames in transit of a two-phase supply (changed with FRAME held) and the waits (247); T311: a family's frames are also published by each frame operation of its section, with FRAME held (`frames_moved`), and the takes of JOBS by faults' sections and the charges they made (debug_stat 264, 265), counters only; T261 A1: the first slot generation of every family made from now on (`ff=vmogen`, test builds), set once at boot and read where a family is made; VID1: `VMO_UIDS`, the shared counter of VMO uids that each hart takes a block from (one `Relaxed` `fetch_add` per 1024 uids, a refusal past `UID_LIMIT` leaves it as it was; the blocks are what keep two harts' uids apart), named in the static and in the `take_uids` call; DL10: each family cell's count of lock takes (`debug_stat` 480), and the watched family's tag and its takes by census path (`debug_stat` 478 and 479; test kernels), all `Relaxed` statistics but the tag's `SeqCst` change between two watches; DL10 F1: each family cell's pointer to its frozen image (`AtomicPtr`, stored `Release` under the family's lock when it changes, loaded `Acquire` with no lock by a fault that holds the address space of a region with a view, which keeps the image's root alive)"),
    "kcore/src/iovec.rs": (29, "IOL5: the count of the route table's visits (`STEPS`, feature `count-visits`, a host test's counter: a `static` `AtomicU64` and its `Ordering` import's use, `Relaxed` `fetch_add`, never built into the kernel); ODV4: `aim`, a route's word for the lock-free looks of a grant's or a move's wait (`RouteWords::aim_ready`: the identity it waits for and a move in flight, `gen << 32 | busy | valid | place`), stored with `Release` by `Vectors` under the route table's lock and loaded with `Acquire` by a wait that then takes the lock only when the step can go on (a stale or absent word sends it to the lock, which answers). ODV2: `RouteWords`, the vector routes as words for readers with no lock: a seqlock (`seq`, even when stable) over the route's generation, object and file, written only by `Vectors` under the route table's lock and read with a retry by the interrupt path, and a `place` word per route (the placement: unplaced, none, or a request for a file) claimed with one compare-and-swap by a first wait or acknowledgement and taken by the placing step, with the counts of the unplaced routes, of the stray bits taken and of the placements the device worker made and could not make (`debug_stat` 371 and 372), the count of readers inside a vector file's operation (`readers`, held against the destruction's frees), and the set of the routes whose placement is requested (`PendingSet`, its words audited in `kcore::deferred`); the host models (`iodomain_vectors_model`, `iodomain_vectors_concurrency`) and `iovec_notice_loom` run them. ODV1, OD337 (2): `owed`, the count of vector routes whose give-back is owed (ended, and not yet credited), `fetch_add` when a route's revoke begins or it ends, `fetch_sub` when its charge is credited (`Vectors::credited`, after the credit, in the section of the take) or it leaks, all `SeqCst` and all under the interrupt table's lock; read with no lock by `iodomain_create` on a refusal for quota or memory (`aia::vec_owed`), which waits for it a bounded time: a call's path takes no `AIA` for it (SCHED-SMP-SPEC (g)); the host tests' models read it the same way"),
    "kcore/src/hview.rs": (7, "OSP3, OD319: `Cell`, the published copy of one handle-table slot (the version word `generation << 1 | occupied`, the entry's object and rights word and its object generation): written by the table's writer under its `HT` lock (the words `Relaxed`, then the version with `Release` after a `Release` fence) and read by any hart with no lock inside an epoch read section (the version with `Acquire`, the words, an `Acquire` fence, the version again: a sequence lock whose value never comes back); modelled under loom and shuttle in `kcore/tests/hview_concurrency.rs` with a negative control for each of the three orders"),
    "klock/src/objcells.rs": (21, "OSP4: the store of object-registry slots: the address of each middle array and block (published with `Release` by the pool's growth under `SLOTGROW`, one writer at a time, read with `Acquire` by any hart; freed only by the store's drop; OSP5: the count of blocks is the pool's `chunks`, `klock/src/slotpool.rs`), each cell's link of the shared free list (`Relaxed`, read and written under `SLOTLIST` or by the grower of a block not yet on the list), and each cell's published generation and liveness (written by the registry's owner in the order that keeps a reader from seeing a live slot with a stale generation, read with `Acquire`) and the sweep's mark (swapped by the marker); the cells' contents are under their `Spin`s"),
    "kcore/src/stdcells.rs": (13, "KLIM12: the host directory's count of slot lookups (`looked`, a std `AtomicU64`, `Relaxed`, host only and not under the model checkers; orders nothing); OSP4: the host tests' store of object slots (feature `std-cells`; and SerialCells, the same over std atomics in every build, for a model whose registry is behind its own lock): each cell's published generation and liveness and the sweep's mark, as in `klock/src/objcells.rs`; KLIM1: the host's job directory (`HostJobDir`: the count of chunks made, stored with `Release` after a chunk is built and read with `Acquire`, and the take counts' stand-in); host only"),
    "klock/src/holdtab.rs": (14, "STR14 (INVARIANTS ST2): the table of the donation graph's hold nodes: a slot's node address (stored `Release` once the node is whole, read `Acquire` by a lookup; emptied before the node goes back through the epoch), its generation (moved on at a free, read by the owner's make), the link of the free list, the directory's chunk addresses (`Release`, never freed before the table), a hart's remote stack head (a free pushes with a `Release` compare-exchange, the owner takes the whole stack with an `Acquire` swap: no pop, so no ABA) and the live count; the other types are the uses of these (their constructors)"),
    "klock/src/ttab.rs": (11, "TTB1 (INVARIANTS TT1): the thread table's shared index: each bucket's head and a record's link and length, the retire list and the count, stored with release and loaded with acquire so a reader inside an epoch section sees a whole record; the model checks (`ttab_model`, `ttab_concurrency`) and two negative controls pin the orders; STR14: `NodeBox::try_new`, the fallible make of a record (the same record's link and length as `NodeBox::new`)"),
    "klock/src/ptab.rs": (10, "ORG3: the sorted walk `next_at_or_after` keeps its place in a bucket by a link reference (the same links, read `Acquire`; no new word); OSP5 item 3 (INVARIANTS PT1): the process table's shared index: each bucket's head and each header record's link (`usize` addresses, written only through `&mut ProcTab`, the owner's, one writer at a time by the borrow since LA1 deleted the shard lock `PROCS`: an insert's link with `Release` after the record is whole, a remove's unlink with `Release`; read with `Acquire` by any hart with no lock inside an epoch read section; a record is freed only through the epoch); each shard's record count (LA1: a plain load and store by the owner, read `Relaxed` by `count`, an administrative look); modelled under loom and shuttle in `klock/tests/ptab_concurrency.rs` with a negative control for the reclamation and one for the publication order"),
    "klock/src/jobdir.rs": (6, "KLIM1: the directory of job slots: the address of each chunk of 64 slots (a `usize` word per chunk in the top array, stored with `Release` by the slot pool's growth under `SLOTGROW`, one writer at a time, and read with `Acquire` by any hart with no lock; a chunk is never freed, so a slot found stays good), the count of slots published (`Release` after the chunk's address, read with `Acquire`), and the slots' link and take-count words (`JobSlot`, relaxed: the free list's link is read under the pool's lock and the take count is a statistic)"),
    "klock/src/iodir.rs": (3, "ODV4: the directory of device-domain cells: the address of each chunk of 64 cells (a `usize` word per chunk in the top array, published with `Release` by `iodomain_create`'s first hold under `IOMMU`, one writer at a time, and read with `Acquire` by any hart with no lock; a chunk is never freed, so a cell found stays good); the cells' generations are `kcore::iodomain`'s and their domains are behind their `Spin`s (class `Iodom`)"),
    "kcore/src/iodomain.rs": (43, "IOL5: the count of the vector slots a walk of a domain looked at (`SLOT_VISITS`, feature `count-visits`, a host test's counter: a `static` `AtomicU64`, `Relaxed` `fetch_add`, never built into the kernel); ODV4: the IOMMU's store split into the unit (`IOMMU`) and a lock per domain (`IODOM`): each cell's generation (`DomainCell::gen`, stored with `Release` under the slot's own lock when a domain leaves it, read with `Acquire` by a lookup with no lock and again under the lock); `IoShared`, the words the unit and the domains share with no lock: `PUSHED` (the commands pushed, stored with `Release` under `IOMMU` as it is let go after a submit, loaded with `Acquire` by a fence's look before it reads `cqh`: `iommucore::cmdq::seen`), `seen` (the most retired a look saw, `fetch_max`, never above the IOMMU's), the counts that say a destruction is unfinished (`releasing`, `revoking`, `detaching`, `SeqCst`: read with no lock by a create's refusal and the device worker), the abandons (stored before a slot's generation moves, so a map step that sees the generation change sees it) and the counters `debug_stat` reads (statistics, `SeqCst` read-modify-writes and a saturating compare-and-swap); the set of dying slots is a `PendingSet` (audited in `kcore::deferred`). Modelled in `kcore/tests/iodomain_cells.rs` (loom) and `iommucore/tests/cmdq_seen.rs` (property and loom), with their negative controls"),
    "klock/src/htdir.rs": (18, "OSP3, OD319: the directory of a handle table's cells: the address of each block (a `usize` word per small chunk and per top entry and per middle entry, published with `Release` by the table's writer under `HT` and read with `Acquire` by any hart in an epoch read section; a block is freed only through the epoch), the count of blocks made (the writer's) and the bytes held (a statistic the table's charge reads); exercised by `klock/tests/htcell.rs` (single-threaded: the publish and acquire pairing is the cell protocol's, modelled in `kcore/tests/hview_concurrency.rs`); OD320: `covered`, the slots the made blocks cover (the writer's, read by its own `extend`)"),
    "klock/src/kdomain.rs": (6, "OSP5: the slot sink (`SLOT_SINK`, a `fn(u32)` stored once at boot with `Release` by `set_slot_sink`, read with `Acquire` by a retire and a reclaim); OSP3, OD319: the pointer to the kernel's one epoch domain, stored once at boot with `Release` and read with `Acquire`, and the `Ordering` import's use in the same file; the domain itself is `klock::epoch`"),
    "klock/src/famtab.rs": (38, "MLK3, OD315 (4), OD347, OD348: the VMO store's table of families (and the queues' hints: raised by a read-modify-write after a push or a death, lowered by one and then the queue and the count of dead places looked at again, `lower_and_look`, `idle_look`, `note_dead`; the count of dead places is a statistic read by the consumer that claims it): each slot's cell address (`Release` on publish and on removal, `Acquire` on a lookup, which then pins the cell inside an epoch read section) and generation (written by the one thread that owns the slot, read by a lookup to compare tags), a cell header's state word (the pin count with a dead bit: a pin is a compare-and-swap that fails once the bit is set, the last unpin of a dead cell hands it to the epoch's retire), its queue flags (swapped to true by the pusher that wins the family's place, to false by the consumer), and the queues' stack heads (a lock-free intrusive stack: push by compare-and-swap, `SeqCst`, consumed whole by the one consumer under `VMOSTORE`); counters (`live`, `retired`) are statistics. Modelled in `klock/tests/famtab_concurrency.rs` under loom and shuttle with the negative controls `fault-famtab-free-early` and `fault-famtab-queue-no-flag`"),
    "klock/src/slotpool.rs": (5, "OSP5, OD316: the pool of free object slots: `chunks`, the chunks of the slot table made so far (stored with `Release` under the growth lock `SLOTGROW` after the chunk's cells exist, read with `Acquire` by `len` and `debug_stat` 342); `drains`, a statistic of the drains made (`Relaxed`, orders nothing; the model checks read it to see a drain happened); the caches are per hart behind `UnsafeCell` (touched by their hart alone, interrupts off) and the list is behind `SLOTLIST`; modelled in `klock/tests/slot_pool_concurrency.rs` under loom and shuttle with the negative controls `fault-slot-reuse-no-epoch` and `fault-slot-list-unlocked`"),
    "kcore/src/portwait.rs": (28, "IPF2: the port gate (the limit; the running count tagged with the port's generation, changed by compare-and-swap with no lock; the ready-work and waiter hints, written under `PORTQ` and read by the block hook; the mark and its per-hart list link), the thread's association words (written by the thread and by the scheduler under its run queue) and the per-hart list heads; the two-step pairs have `SeqCst` fences, checked by `kcore/tests/port_hook_concurrency.rs` under loom"),
    "kcore/src/obsrec.rs": (43, "OLF5: `matched`, the signal word a `Mask` record was matched with, stored with `Release` by the mutation that unlinks the record (under the object's lock, before the unlink) and read and cleared by the record's own thread, `Acquire`; the `on` flag is stored `Release` and read `Acquire` for the same pair, since a waiter may read itself unlisted with no lock; OSP4 phase 2: the observer records, one atomic per field (the `q` flag: whether the record is on a port's list under `PORTQ`), read and written only under the lock of the object whose list a record is on (or by the registry's owner for a record on no list): `Relaxed`, ordered by that lock; ORG2 (K22, P14): the free stack of records, a tagged head (a compare-exchange whose tag is against ABA) and one `free_next` link per record, which a record on the stack or taken off it by one admitter alone writes, so the admission needs no lock; IPF2: a waiter record's bucket, and the link and flag of the per-hart list of waiters to refile (`refile_next`, `refile_queued`: a swap lists a record once, the drain swaps the list out); WN1: the link and flag of an answer's wake chain (`wake_next`, `wake_queued`: a `AcqRel` swap claims a record for one chain, whose owner alone writes and reads its link, and clears the flag by a swap, `AcqRel`, so that it takes in what a claimant that lost wrote before it)"),
    "kcore/src/observe.rs": (19, "OSP5 item 5: `ObsCounters::port_room` (the ports the registry's answers have room to name, stored under `OBJ0` where the answers grow, read by a lock-free `port_create`, which counts its port only within it, `port_made`), copied with the counters; OSP4 part 3: `ObsCounters`, the observers' counts in `Shared`: `on` (the registry observes, set once by `obs_enable`), `registered` (records on a list: moved `Relaxed` under the lock of the list a record joins or leaves, exact; read by the audit, which runs alone), `lost` (a defect counter), `threads` and `ports` (the room a caller's answer makes, read before any lock: a count that moves meanwhile is covered by the answer's chain, WN1); `Relaxed`, nothing is ordered by them (the lists are ordered by their locks); and the port units' counter the cascade adds to (`Shared::port_units_cell`, a statistic)"),
    "kcore/src/object.rs": (105, "OSP6 (OD324, INVARIANTS IF1 and SW1): the in-flight collector's words, all `SeqCst`: each cell's `Aux` (`infl`, the in-flight count with its `LISTED` bit, changed by compare-and-swap in the step that moves a queued entry, never below zero; `ilink` and `glink`, the links of the shared in-flight and grey lists through the cells; `gc`, a candidate's count during a pass, the pass's own), and in `Shared` the count of objects in flight (`inflight`), the heads of the two Treiber lists (`ihead`, pushed by the first entry of an object, taken whole by a pass; `ghead`, pushed by the barrier, taken by the flood) and `pending` (a barrier between its mark's swap and its push, which the flood's decision waits out), copied when the observer records' table grows. OSP5 item 5 (the list room is gone with ORG1's intrusive lists): the collector's mirrors `hint_threshold` and `hint_wanted` (stored where the registry changes its threshold and `wanted` flag, read by `Shared::trigger_due`: a hint, a creation past it goes to the full path, which decides), `SeqCst`, copied when the observer records' table grows; OSP5: the registry's counts as atomics in `Shared` (`live`, `promised`, `cap`, `next_koid`, `first_gen`: the full path moves them under `OBJ0`, every creation (`Shared::admit_live`, one word: live plus promised) and a destruction, `Shared::release_slot`, by compare-and-swap loops (`update_usize`, `update_u64`, `SeqCst`) against the cap and the koids' end; copied when the observer records' table grows); OSP4 part 3: `Shared::credits_owed`, the count of the registry's credits not yet applied (pushed with the credit, zeroed with the drain, under `OBJ0`), read `SeqCst` by a hot call that a job's quota refused (QUOTA with credits owed goes to the full path); `Shared::restart_due` (the negative control `fault-collect-restart` only); the `Barrier` impls and the cells-only helpers (`at_in`, `with_obj_in`) name no new atomic. OSP4 phase 2: the same counters copied when the observer records' table grows (`Shared::with_recs`); OSP4 phase 2: `Shared`, the part of a registry a call reaches with no `&mut Registry`: the IPC meter and cap (PL8), the garbage events (KSC6), the port units (OF3), the sweep's phase and epoch and the grey count (the write barrier `Shared::shade`, SW1; see `GREY`); and KSC6, OD301: `Registry::short`, the flag a refused admission sets (`note_short`) and `take_short` clears, in the section that refused the call, where `trap::room_decide` takes it and asks `room_step` at once (the registry is behind the object lock; the atomic is only so that the admission, which holds the registry by shared reference, can note it); ORG1: the registry's per-hart-summed slice count (`slices_paid`, `Relaxed`), the intrusive dying list's link in each cell's `Aux` (`dlink`, written only by the owner of the list the object is on), the peer-death counters (`dead_peers`: bumped after the survivor's word, taken by a swap, `SeqCst`) and K6's `short_binds` (a counter, `Relaxed`); ORG1, the leak oracle of the dying lists: `dy_refs` (references pushed, references paid) and `dy_shells` (shells begun, shells ended), four `Relaxed` counters in `Shared` (and their copies when the table grows) that only the oracle (`Registry::dying_owed`, `debug_stat` 326 and 366, the models) reads, never a decision"),
    "kcore/src/irqown.rs": (3, "OSP5 item 4, OD316: `IrqOwners`, one `AtomicU32` per interrupt source naming its owner's slot (a hint; the object's own state under its `OBJ` is the authority): stored with `Release` by `interrupt_create` before the source is unmasked, loaded with `Acquire` by the external-interrupt path (no lock), cleared by a compare-and-swap in the owner's cleanup so a newer owner's store is kept"),
    "kcore/src/pagemap.rs": (4, "OD228: `PROMISED_BUILDS`, the count of promised index-leaf builds in progress (`promised_build`), set and cleared by the hart that holds `JOBS` around its insert of a leaf; the heap reads it with its own check that this hart holds `JOBS`, so another hart's read means nothing; and `PROMISED_BYTES_BUILT` (OD229), a statistic of the bytes promised to the leaves built, added to under `JOBS` and read by `debug_stat` 260"),
    "kcore/src/donate.rs": (20, "TTB2 (OD352): the donation graph's `Side` of a thread, what other threads read with no lock: the effective priority and height (mirrors, stored `Release` under the thread's `PI` lock, read `Acquire`), the generation of the out-edge (bumped `Release` under the lock; a walk that read it under one lock and finds it unchanged under the receiver's lock knows the edge is the same), and what the thread last contributed to its receiver with its links in the receiver's list of donors (`Relaxed`, owned by the receiver's `PI` lock, which every reader and writer holds); the other types are the uses of these (their constructors and the loads in the audit); STR14: the host graph's hold nodes (`HostGraph`: a counter of the nodes made and two of the lookups made and the places they looked at; test oracle only)"),
    "kcore/src/futex.rs": (44, "NR10, F3: `FutexNode`, a sleeper's place in the futex table, which lives in its thread's record (the thread record's `futex` node): its fields are atomics only so that the record is `Sync` and the node can be named by address (`Nodes`). Every link and key field (`prev`, `next`, `key_prev`, `key_next`, `lvl_prev`, `lvl_next`, `head`, `lvl`, `bucket`, `mask`, `prio`, `owner`, the key words) is written `Relaxed` only under the lock of the bucket the node is in (or by its own thread while the node is not linked), and read under the same lock; `state` (`QUEUED`, `WOKEN`, `GRANTED`, `DIED`) is the one word the sleeper reads without the lock: the ender stores it **last** with `SeqCst` (the end of its touch of the node) and the sleeper reads it with `SeqCst` before it lets the node go; `bucket` is also read without the lock by a sleeper that is looking for its bucket (`leave_at`, which locks it and reads it again); `stale` is a flag a change of priority sets (an `AcqRel` swap) without any bucket lock and the waiter's own refile takes (an `AcqRel` swap); the longest key walk and the per-bucket counts are statistics (`Relaxed`). Modelled in `kcore/tests/futex_concurrency.rs`, `futex_requeue_concurrency.rs`, `futex_shared_concurrency.rs` and `pifutex_concurrency.rs` under loom and shuttle"),
    "kcore/src/timer.rs": (14, "K19, ORG2: `CpuTimers::count`, the CPU-clock timers in the list plus the places promised to a `timer_set` that planned and has not synced, an `AtomicUsize` bumped by `fetch_add` at a promise and dropped by a leave, a release or the end of a subject (a statistic since KLIM2: there is no cap to admit against) and read by the audit and `cpu_armed`; tested in `kcore/tests/cpu_list_concurrency.rs`. KLIM2: `CpuTimers::walk`, one `AtomicU64` that is the cursor of the walk of every subject (the walk's number above 8 bits, the bucket it is in below them): a hit that names no subject bumps the number and puts the bucket at 0 (a `SeqCst` compare-and-swap loop), a hart that finished a bucket moves it on with one `SeqCst` compare-and-swap that a restart in between defeats; a hint of where the walk goes next, under no lock and holding none (the cursor inside a bucket is under that bucket's `CPUTIMERS`); tested in `kcore/tests/cpu_clock_model.rs` (`scan_all_is_bounded`). OF1, OD267, OSP4: `Hints`, the per-hart look-ahead of the timer queues (the soonest soft and hard expiry of each hart, two `AtomicU64` arrays of one cell per hart): written with plain `Release` stores under the hart's `TIMERQ` by every change to its queue, read with `Acquire` by that hart's tick and by `program_timer` with no lock, as a hint (a stale answer costs one lock round or one early interrupt, never a missed expiry: the arming is published before the lock is let go); and `Queues::counted`, the timers that exist or are being made, an `AtomicUsize` bumped with `AcqRel` before a creation reserves every hart's room (one `TIMERQ` at a time) and dropped by a destroy, so each hart keeps room for every timer; tested in `kcore/tests/timer_concurrency.rs` under shuttle. CLK1: `Queues::clock_low`, one `AtomicU64`, the chunk of clock cells a `clock_new` starts at (the chunk below a count of retired cells): lowered by `clock_retire` and moved up by a search that found a chunk full, both by compare-and-swap, so a search that raced a retire does not pass it; tested in `kcore/tests/timer_clock.rs` and, the race, in `kcore/tests/timer_concurrency.rs` under shuttle"),
    "kshared/src/sync.rs": (18, "the re-export of the atomics (core's, loom's or shuttle's): the layer itself"),
    "kcore/src/dirty.rs": (3, "STR6, OD394; STR25, OD451: a job's count of the dirty pages it pays for (`Level::paid`, `SeqCst`, added to and lowered by `Jobs::dirty_add` and `dirty_sub` on the job and each ancestor, read with one load by `Jobs::dirty_paid`: no lock, and no order with any other word, since nothing waits on it; a stream write refused at a limit reads it for its `a2`)"),
    "kcore/src/sockbuf.rs": (4, "IPK2: the work counters of a socket call under the end's lock (`WORK_COPIED`, `WORK_MOVED`, feature `count-visits`, a host test's counters: two `static` `AtomicU64`s, `Relaxed` `fetch_add` and `load`, never built into the kernel)"),
    "kcore/src/hold.rs": (14, "STR1, OD394: a hold waiter's node (`HoldWaiter`, on the waiter's stack): its links, linked flag and `gone` mark are written only under the hold's lock (the VMO family's `VMO` lock, `Relaxed`, atomics so that the node is `Sync` while the granter reaches it through the list on another hart), and its `granted` mark is the one word the waiter reads with no lock (`Acquire`, after the granter's `Release` store, the granter's last touch of the node); modelled in `kcore/tests/hold_loom.rs` (loom, shuttle, with the negative control `fault-hold-release-wakes-nobody`); STR14: `UnlinkedNodes`' counter of ids (a static `AtomicU64`, the default of a graph-less host test: ids that resolve nowhere; the kernel's nodes come from `kernel/src/thread.rs`)"),
    "kcore/src/fence.rs": (12, "OMM2: a fence sleeper's node (`FenceSleeper`, on the sleeper's stack): its links, linked flag and `lent` are written only under the fenced VMO's family's `VMO` lock (`Relaxed`, atomics so that the node is `Sync` while the walker reaches it through the list on another hart), and its `woken` mark is the one word the sleeper reads with no lock (`Acquire`, after the end's `Release` store, the end's last touch of the node); modelled in `kcore/tests/fence_model.rs` (loom, shuttle)"),
    "kcore/src/pager.rs": (18, "AVR2: a waiter node that is a read request carries its key and request address in atomics (`vmo_id`, `vmo_uid`, `page`, `req`, `Relaxed`, written under the pager's `OBJ` before the node is linked) and the request's state word (`aread::Word`, INVARIANTS AR1; `register` and `take` are its compare-and-swaps); OMM1: OMM1: a pager waiter's node (`WaitNode`, on the waiter's stack): its request, links and linked flag are written only under the pager object's `OBJ` (`Relaxed`, atomics so that the node is `Sync` while other harts reach it through the list), and its result word is the one the waiter reads with no lock (`Acquire`, after the ender's `Release` store, the ender's last touch of the node); modelled in `kcore/tests/pager_waitlist.rs` (loom, shuttle) and `klock/tests/waitlist.rs` (loom, Miri: the node freed as soon as its result is seen)"),
    "kcore/src/starved.rs": (9, "AVR6, the two statistics counters `S5_ENDS` and `OTHER_FLUSHES` (`Relaxed`, `debug_stat` 401 and 402, read by the suite, nothing built on them);, OD417, PG4: the no-lost-wake pair of a starved swap read as traits over the cells (`Cell32`, `Cell64`: their `core` atomic impls for the production statics of `kcore::swap`, and `crate::sync`'s for the loom and shuttle models): `SeqCst` loads, a `fetch_max` raise and compare-and-swap lowering, with the store-load fences the pair needs (`tests/swap_starved_loom.rs`, `ksys/tests/swap_events.rs`)"),
    "kcore/src/swap.rs": (46, "AVR6, OD417: the areas' starved marks (`STARVED`, one `AtomicU32` a table slot: the highest effective priority of the starved waiters plus one, set and cleared only under the area's pager `OBJ`, loaded `SeqCst` by an answer after the writes in flight went down: `kcore::starved`) and the count of threads waiting for a page out on swap (`WAITING`: `SeqCst`, a waiter adds before it looks at the page, the call that takes a slot away loads it after the free); OMM1: the areas' table (`AREA_IDX`, `AREA_GEN`, `AREA_NO`, eight slots: an attach claims a slot by a compare-and-swap of its index word, stores the generation and publishes the number with `Release`; a death clears the number then the index; a reader loads index, number (`Acquire`), generation and index again and checks what it found under the pager's `OBJ`) and the writes and reads in flight (`WRITES`, `READS`: `SeqCst` adds under each area's `OBJ`, read with no lock by a room wait's check, P17, the ledger's audit and `debug_stat` 298); T324, OD254: the staging count (`STAGING`: the write-outs between their begin and their stage, `AcqRel`; the ledger does not read the books while it is not 0), the swap switch (`ON`: set when an area is attached, read with one load by the calls that may need to make room, a hint), the pending hint the idle loop reads (`SWAP_PENDING`), the idle backoff (as `kcore::reclaim::IdleBackoff`: two plain `Relaxed` atomics a hint is read from, never a decision) and the four counters of `debug_stat` 292 to 295 (written, read, given up, failed: `Relaxed` adds, read for reports only); AVR6's test knobs, inert unless a test kernel's suite sets them (`debug_stat2` 404 to 406: `WITHHOLD_IN` makes `in_begin` find no frame for a read, `STALL` (the area's slot plus one) with `ENTRY_MID`, `ANSWER_DONE`, `TIMED_OUT` and `STASH` (the feature `test-knobs`: the production kernel has none of them) make the entry/answer interleaving of the no-lost-wake pair on purpose, all `SeqCst`, written by the test's call, read by the entry and the answer; none is a decision of the kernel's own)"),
    "kcore/src/reclaim.rs": (17, "T321, OD251: the idle backoff (`IdleBackoff`: the time before which no idle batch runs and the wait, two plain `Relaxed` atomics a hint is read from, never a decision of correctness), the reclaim counters `debug_stat` 287 to 291 read (pages dropped, refaults of aged pages, pages aged, passes, victims kept), each a plain `Relaxed` atomic nothing decides on, and `RECLAIM_PENDING`, the hint that some family may hold a clean page of a pager's VMO (written under `VMOSTORE` as the family list changes, read by the idle loop with one load; a stale answer costs one look)"),
    "kcore/src/pressure.rs": (18, "T320, OD236 (4): `PressureCell`, the memory-pressure level and its inputs, each one atomic word (the four marks, the free commit, the commit term of the input (T343, OD308: the free commit with the heap's headroom at its target, stored by the same note after the room, no new read-modify-write), the free frames, the level, the count of changes, a sequence number every input change bumps so a settle that raced goes round again, and the level the objects show): written with plain stores by the ledger at every charge and credit (under `JOBS`) and by the leaf allocator at every change of its free count (under `PALLOC`), read with one load by the wake commit, `debug_stat` and the object-creating call; the level is settled with a compare-and-swap so that two writers never undo one another's step; tested in `kcore/tests/pressure_model.rs` (two real writer threads included)"),
    "kcore/src/ticket.rs": (13, "the ticket lock protocol, modelled under loom and shuttle"),
    "kcore/src/frame.rs": (9, "the frame database's per-frame `Record` (T271, OD224, OD225): a reference count, a pin count (T323, OD253; MLK1, OD315: changed by compare-and-swap like the reference count, with no lock, and read by the reclaim steps through `is_pinned`), the debug IOMMU mark (IO3) and, since T271 PR B, a heap run's order on its first frame (set and cleared under `HEAP` and `PALLOC` by `palloc::RunLeaf` as the run is taken and given back) as atomic words, written by `FrameDb` by compare-and-swap with no lock (MLK1: `FRAME` is the frame ledger's audit's, taken with the other harts stopped) and, for a frame moving between the leaf allocator and a hart's cache, by `palloc::CacheLeaf` under `PALLOC` with compare-and-swaps 0 to 1 and 1 to 0 (no holder of a frame record can name such a frame); the shuttle test `fcache_concurrency::two_layers` runs both sides, and `frame_concurrency` (loom and shuttle, with the negative control `fault-frame-plain-store`) runs the last two drops, a pin against drops and an allocation against a drop"),
    "kcore/src/handle.rs": (8, "a handle table's growth record (`Growth`, MM5, KSC4): its slot growths, the count the last settle with its job saw and its clamp flag, read with no lock through the process's address-space cell by the end of every call so a call that grew nothing in its own table skips the charging pass (the old process-wide counters are gone); and the next table identity, the counter a port binding names the table it was made through by (L21c)"),
    "kcore/src/aspace.rs": (24, "VID4, OD418 (3): `HOLD_UNITS` (debug builds only: the units a one-hold climb or scan did, one `Relaxed` `fetch_add` each, read by `kcore/tests/chain_hold_units.rs`, nothing decides by it); `CHAIN_ONE_HOLDS` (`debug_stat` 395: the walks up a chain of links that finished in one hold of the family's lock after two restarts: one `Relaxed` `fetch_add` each, a statistic that orders nothing and no decision reads); `DmaBudget`'s two words (ODV3, P18: the pages DMA VMOs hold together and the cap, every family's store holding the one budget, a build's room reserved by one compare-and-swap with no lock of another family), `DRAIN_PENDING` (T207 PR 3c: set when a VMO is dying, read after every call and fault so the common case costs one load; the list itself is under the VMO lock), `NEXT_OWNER` (T207: the counter of address-space owner ids, one fetch_add per space made, never reused), `PAGER_NEED_PENDING` (MM9: set when a pager page was missing, read after every call so the common case takes no lock), `DRAINS_QUEUED` and `DRAINS_DONE` (OMM4: counts that only grow, a `SeqCst` `fetch_add` when a VMO starts dying and when its last page goes back, read by a call refused for room as the goal and the progress of its help to the drain; `NOTICE_PENDING` went in OMM4, the notices being the memory worker's item), `COPY_PENDING`: set when the VMO store logged a page that makes translations stale (MM8), read by the kernel after every call and fault so the common case costs one load; the log itself is under the VMO lock), the shared table counter `TableCount` (T297: the tables built for a space's regions, read by the frame audit through the AsCell with no AS lock while it holds the memory locks), `WALKS_ENDED` (T335 C, OD283: the count of walks over a VMO's mappings that ended, bumped under the family's lock by the end of each, read by a thread a walk held off, which sleeps until it moves); VID1: `HOST_UIDS`, the host tests' and the boot helpers' one counter of VMO uids (behind `Vmos::host_uids`) (`Relaxed`, one `fetch_add`; the kernel takes its uids from `MemAccess::uids`, never from this)"),
    "kcore/src/jobsched.rs": (12, "KLIM12: the harts' pending cells (`CpuCells`, 8 words a hart: a job slot, the slot's generation and the nanoseconds not yet in the records; every update is a compare-and-swap of that one word, `AcqRel`, by the owning hart, a cell's eviction or the end of the job; the readers' loads are `Acquire` and the records' adds `Relaxed`: no ordering pair, the figure is exact when nothing charges; tested under real threads in `ksys/tests/job_walk_cost.rs`); per-job CPU and real-time accounting (SCHED-SMP-SPEC 4.10, L8): each hart charges the running thread's job with no lock, one atomic for the CPU total and one that packs the real-time window with its used time so a boundary is one compare-and-swap; tested under real threads in `kcore/tests/jobsched.rs`"),
    "kcore/src/asid.rs": (15, "OLF1: the allocator itself is one word, generation and next ASID, taken by compare-and-swap with no lock; the allocator's current generation, published for a return to user mode that holds no big lock (L19): written under the big lock when the generation turns, read with acquire; and (T312, T205 item 3) `AsidSet`, the ASIDs an address space may be cached under (the atomics of `klock`'s address-space cell, which holds the type): the space's current ASID and generation and the old ASIDs and their newest generation, written by the installing hart before its `satp` write and read by the unmapper after it changed the table, in the order `ranon` has for the hart set (a store-buffering pair with a full fence on each side); OLF2: installs and prunes on several harts are serialised by no lock: both words carry a change count and are changed by compare-and-swap, the old generation by `fetch_max`, and a prune keeps the current ASID; modelled under loom and shuttle in `ran_on_concurrency`, with two negative controls"),
    "kcore/src/attention.rs": (17, "KSC2, K6: the per-process attention word (`Word`: bumped with SeqCst after a kill, stop or suspend is marked, read by the harts that run the process), and the two published words of a hart (`cur_pid`, `attention_seen`) its functions take by reference from the kernel's per-hart record: the Dekker pair of publish, fence, read and bump, fence, scan, modelled under loom (`attention_concurrency`, with a negative control for each order) SFU3: `published_pid` and `leave`, the functions that read and clear a hart's published process through the reference the kernel passes (`Relaxed`: the protocol's two fences order them, and the loom model calls these same functions)"),
    "kcore/src/fp.rs": (2, "OLF2: `Tokens`, the claim tokens' counter: one `AtomicU64`, `compare_exchange_weak` to the next value, `Relaxed` (a token only has to be unique; what it names is read under the thread's lock or by the claim cells)"),
    "kcore/src/harts.rs": (5, "KSC5, OD279: `AtomicHartSet`, the atomic hart sets (`online`, `idle`, `overloaded`, the pokes, `ran_on`): one `AtomicU64` a word (a word per 64 harts, sized once at boot), each operation on one word with the ordering its caller needs (a hart's bit is one `fetch_or` or `fetch_and` on its word; a read of the set is a read of each word in turn: the arguments are per hart bit and per word, see `kcore::ranon` and INVARIANTS TLB1); and the boot's hart count (`set_boot_harts`, one compare-and-swap, `boot_harts`), written once before the other harts start; modelled under loom and shuttle in `ran_on_concurrency`"),
    "kcore/src/collect.rs": (23, "ORG3 (OD355, INVARIANTS P10, P11, P12): the collector's words (`Words`), the state calls and the collector thread share without a lock: the threshold (`Release`/`Acquire`, the collector stores it under its lock), the asked-for flag `wanted` (one `SeqCst` swap to ask, one to begin a pass; `SeqCst` so the sleep's prepare-then-look and the ask-then-kick pair hold, modelled in `kcore/tests/collector_sleep.rs`), the pass's results in the order they are stored (`last_freed`, then `ended_at`; read once each in the reverse order, `kcore/tests/collector_room.rs`), `began_at`, `unfinished`, `unproductive`, and the lift's three counters (`lift_asks` added by any call, `lift_began` and `lift_served` stored by the collector; the thread alone applies the priority, `kcore/tests/collector_lift.rs`)"),
    "kernel/src/user/collector.rs": (35, "KSC6, OD301, SFU7 (OD306: three more counters, the refusals that asked, the lifts, the asks the pressure level made; `debug_stat` 329 to 331): the collector's statistics, plain `Relaxed` counters read by `debug_stat` 320 to 324, 328 and 329 to 331 and by tests (the passes begun and the slices run by the collector thread and by creating calls short of room, the passes ended, the instructions the thread retired in its units), and the thread's id (`TID`, stored once at boot with release, read by `kick` with acquire to wake it); nothing decides on a counter, and the thread's wake protocol is the prepare-first sleep (`thread::wait_prepared`, ORG3); the starvation bound's words (`SINCE`, `STARVED`, `LIFTED`, `BUSY`, `STARVE_LIFTS`, `LAST_LAG`: `SeqCst`/`AcqRel` flags written by the thread and by the timer tick, the priority a function of the flags set until they are stable, `collector::apply_priority`); `UNITS_UNCOUNTED` (`SeqCst`, the obj0-devices smoke's second fix): the units between their start and their counts, read only by `debug_stat` 367, so its reader sees every pass that began or ended counted"),
    "kernel/src/user/timers.rs": (7, "KSC5, OD279: the pointer to the kernel timer object's `Hints` (made once at `init` for the machine's hart count, leaked, read by the tick with acquire), and the `Ordering` import's use in the same file; the hints themselves are `kcore::timer::Hints`; OSP7: the count of the timers the tick raised with no object lock (`TICK_RAISES`, `debug_stat` 346, a counter, `Relaxed`); CLK1: the directory of the clocks' chunks, one `AtomicPtr` per slot, null until a chunk is made: published once with an `AcqRel` compare-and-swap (the loser drops its own chunk), read with `Acquire`, never changed or freed after; the directory is in blocks (`DirBlock`), the type named once more"),
    "kcore/src/wallclock.rs": (5, "CLK1: a clock cell's `gen` (odd while a clock object owns the cell: stored `Release` by the one taker or the one retirer, read `Acquire` and again after an `Acquire` fence, so a reading of a retired or reused cell is dropped) and a chunk's `free` bitmap (a cell is taken by an `AcqRel` compare-and-swap of its bit and given back by an `AcqRel` or); the setting itself is `clockmodel::page::Page`, modelled in `clockmodel/tests/page_loom.rs`; one writer, the holder of the clock object's `OBJ`; `kcore/tests/timer_concurrency.rs` under shuttle"),
    "kcore/src/ranon.rs": (15, "T261 PR 3, OD158 (1), TLB2: the `ran_on` hart mask of an address space (the atomic of `klock`'s address-space cell, which holds the type), set by the installing hart before its `satp` write and read by the unmapper after it changed the table (a store-buffering pair with a full fence on each side, modelled under loom and shuttle in `ran_on_concurrency`), cleared by a hart's own going offline; and six statistics for the tests, the harts fenced for the space in all, the harts the last shootdown reached, and (T312) the flush steps made for it by what they named: ranges, whole ASIDs, the whole TLB, and the pages the ranges named (`debug_stat` 272, 273, 275 to 278)"),
    "kcore/src/fmap.rs": (2, "KLIM6: the test-only count of the entries an iteration of an `FMap` stepped over (feature `count-visits`, host tests; not built into the kernel): one relaxed `fetch_add` and its load, no ordering with anything"),
    "kcore/src/park.rs": (4, "the park word of the block/wake protocol (PK1), modelled under loom and shuttle"),
    "kcore/src/suspend.rs": (2, "the stop-owed flag of a thread (TTB3): its own user part, written by the holder of the thread lock, read lock-free by the thread; modelled in suspend_model and thread_flags_concurrency"),
    "kcore/src/msiid.rs": (7, "IOL5: the count of the identity slots and bitmap words the table's indexed walks visited (`STEPS`, feature `count-visits`, a host test's counter: a `static` `AtomicU64`, `Relaxed` `fetch_add`, never built into the kernel); ODV2: `IdWords`, every identity's state as one word (`IdWord`), stored with `Release` by the writer (`MsiIds`, under the route table's lock) at each transition and loaded with `Acquire` by any reader with no lock (`msiid_words`, `iovec_notice_loom`); the per-file sets of work are `PendingSet`s (`kcore::deferred`, audited there). `IdSet`, the identities a hart claimed from its IMSIC file and has not yet delivered: kept in the hart's own record (not on the trap stack, KT13), written by that hart's trap and emptied by its delivery under the lock; atomic only so a shared `PerHart` can hold it, never touched by another hart"),
    "kcore/src/latch.rs": (4, "the one-way latch, modelled under loom and shuttle"),
    "kcore/src/pause.rs": (10, "T284 pause detector ring: one writer (the hart, interrupts off), any reader, one word per sample so no reader sees half of one; the ring of late-interrupt records (`LateRing`): one writer the same way, eight words a record, so a reader on another hart may see a record half replaced (a diagnostic line, read after the window it describes)"),
    "kshared/src/usync.rs": (29, "T287 and LSC3 (OD375): the user libraries' protocols over a futex, on words in the callers' own memory, each sleep a compare the futex makes under its table lock: the semaphore's count; the mutex's 0/1/2 word; the condition variable's sequence word, count of waiters and address of its mutex (`cond_wait`, `notify_one`, `notify_all`, `SeqCst`: the order of the two sides is in the module's comment); the read-write lock's one 64-bit word (holders and waiting-writer bit in the futex half, sleeper counts above, every change one `SeqCst` step). Modelled under loom and shuttle over a model futex (usync_concurrency)"),
    "kcore/src/sched2.rs": (2, "`Home`, the thread's hart: written under run-queue locks, read lock-free (L11b, shuttle model)"),
    "kcore/src/sched_smp.rs": (40, "the scheduler's shared state: marks, pokes, hints, transit slots, counters (L11b, shuttle model `rq_concurrency`; the hint's `key` is read and written only under the hart's run-queue lock), and the three global masks, hints published at the release of a run-queue lock (SC2), and the placement policy, one byte read at each wake (PM4)"),
    "kernel/src/arch/aarch64/mod.rs": (10, "the AArch64 stub (AR1): the two statistics the riscv64 layer has (T206), the two FP return counters (OSP4 part 3, debug_stat 337 and 338) and the slow entry saves (OSP7, debug_stat 343), never run"),
    "kernel/src/arch/riscv64/irq.rs": (2, "the count of windows made inside syscalls (T206, a statistic read by `debug_stat`)"),
    "kernel/src/ledger.rs": (26, "the kernel's reserve below the commit limit, set once by the audit's `init` and read by `debug_stat` 236 (T255); the frame ledger audit (T294): the baseline of frames boot left that no term counts and the flag that it is taken, the debug check's teardown count and the flag that an audit is asked for (made by an idle hart, so no teardown pays for every process, T335), and the table of processes on their way out, one record for each address-space cell, made once at boot and read through an `AtomicPtr` (KLIM8; a pid, a table root, a charge, the region records it paid and whether its tables are being freed in slices for each, T297, written under the object lock or the memory locks and read by the audit under both; and T349: the count of frames the audits have found held by dying mappings alone (`HELD_SEEN`, a statistic: `fetch_add` by the auditing hart with the others stopped, `Relaxed`, read by `debug_stat` 383)"),
    "kernel/src/percpu.rs": (180, "T284 (test kernels): the hart's last return from a trap (`resume_pc`, `resume_at`, `resume_cause`, `resume_a7`, `resume_in`, written by `trap_epilogue` by the hart itself), last halt (`halt_in`, `halt_out`) and last switch (`switch_at`, `switch_from`): each written and read by its own hart only, interrupts off, `Relaxed`; IPF3: the SHARED futex waits that slept and the SHARED wakes that woke someone on the quiet path (`quiet_shared_sleeps`, `quiet_shared_wakes`: statistics, `fetch_add` by their own hart with interrupts off, `Relaxed`, summed by `debug_stat` 381 and 382); OMM4 (LA5 O2): the hart's mark that it is inside a reclaim drop's stretch with interrupts off in which no switch point may come (`no_switch`: set and cleared by its own hart with interrupts off, `Relaxed`, read by `irq::window` and `thread::preempt_point` on the same hart for a debug assertion); MLK follow-up (smoke run 48292281023): the hart's mark that a hot call slept on the quiet path and fell back (`quiet_moved`: set and taken by its own hart only, with interrupts off, `Relaxed`); MLK4, OD349: the hart's slot-flush request (`slot_flush`: set by another hart that wants this hart's cached kernel-stack slots back, cleared by this hart at its next safe point, `Relaxed`, a hint) and the run, slot and generator cells' mirrors (`OwnerCell`); LGS2, OD341: each hart's cell of the commit counter (`commit_stock`: compare-and-swaps by its hart, a swap by a draining hart, `kcore::commit`) and its count of credits merging into it (`commit_merging`: `fetch_add`/`fetch_sub` by the crediting thread, `SeqCst`, read by a summing refusal: the Opus re-review) and the depth inside a heap account path (`acct_path`: set and read by its own hart only, with interrupts off); LA1 (OD326), the lock census: `path` (the hart's path tag, an `AtomicU16`) and `refilling` (the depth in a per-hart cache's refill or drain, an `AtomicU8`), each written by its own hart only, with interrupts off, by plain loads and stores (no read-modify-write), read by other harts only to print; and `census`, the place for the hart's table (`klock::census::Slot`: an `AtomicPtr` stored once at boot before the other harts start, never freed); the depth in work of no thread (`uncharged`, the OSP7 follow-up: set and read by its own hart only, with interrupts off); OSP4 part 3 re-review B3: where the running thread's saved FP and vector copies are (`run_fp_bufs`, written beside `running` under `TT` by `pick_next` and by `set_fp_bufs` for a hart that runs the thread, read by the lock-free return of the same hart with interrupts off); OSP4 part 3: the running process's handle-table cell `cur_ht` (written by its own hart where `cur_as` is, read by the hot calls of the same hart at entry), and the object-lock hold record of `debug_stat` 318 (`obj_hold_max`, `obj_hold_at`, `obj_hold_depth`: written by its own hart with interrupts off, the max swapped to 0 by the reading on the same hart); per-hart state, touched by its own hart or read by others: the audited per-hart layer (including the FP and vector claims, T166, the process and address-space lock of the running thread for the lock-free calls, L14 and L17, and the per-class magazine lengths of MM4, and the frame cache length mirror of L16, and the hart state of PM1, and the library text range of the running process, AB8, and the depth inside heap::nofail of KT9, and the depth inside heap::transient of OD227: set and read by its own hart only, with interrupts off, and the promised build's reserve-draw flag of OD228: set and read by its own hart only, under HEAP with interrupts off, and the syscall-window flag of T206: set and read by its own hart only, and the order test's probe flag and count, T288: set and read by its own hart only, and T311's open family, fault mark and promised-build depth of a memory section: set and read by its own hart only, with the family's lock held and interrupts off, and the running thread's preemption-point counts of AC6 (KW1, `debug_stat` 300): set and read by its own hart only, with interrupts off, carried on the thread's stack across a switch), and OF1's count of kernel timer object expiries run on the hart (`timer_fired`: a statistic, bumped by that hart's tick and read by the boot self-test), and WOB2's per-hart wake flag (`wake_sync`: set by the call that decided a hand-off, read and cleared by the same hart where it makes its wakes, with interrupts off), and KSC2's per-hart attention counters (kicks received and traps that found the process's word moved: statistics, `debug_stat` 316 and 317) and the attention word's `seen` (written by its own hart only, read by the quiet checks of the same hart); KSC5 (OD279): `Table`'s pointer to its other harts' elements and its length, written once at boot (release) before the other harts start and read with acquire; LGS3, OD342: the hart's depth inside the job ledger's gate (`ledger_open`: written by its own hart only with interrupts off, `SeqCst` at the outermost entry and exit, read by the frame ledger's audit on another hart); TTB1: the address of the running thread's record (`running_rec`: written by the switch and by `init` and `join_scheduler` for its own hart, read by that hart with interrupts off), and `run_fp_bufs` is now written by `pick_next` from the incoming thread's record rather than under `TT`; ORG1: the hart's counts of the dying-list slices its payers paid (`slices_paid`, `slices_off_path`: debug_stat 333 and 334, summed at read, written by the hart with interrupts off, `Relaxed`); and the hart's mark that it holds the others stopped (`stopping`: set and cleared by its own hart with interrupts off around `quiesce::stop_others`, `Relaxed`, read by `thread::preempt_point`); HR1 (debug builds): the records on a wake chain this hart has made and not delivered (`chain_owed`: added to and taken from by its own hart, swapped to zero by the check, `Relaxed`)"),
    "klock/src/owner.rs": (3, "`OwnerCell`'s mirror of the value (T255, FC1): written only by the owner hart after its closure, read by any hart as a hint (a frame cache's length, which the leak oracle and the frame ledger read)"),
    "klock/src/census.rs": (7, "LA1 (OD326), the lock census: one hart's table of words (`Census`: per path the entries and per class the takes outside and in a refill, plain loads and stores written by the owning hart only with interrupts off, read by other harts to print: no read-modify-write, like `stats`) and `Slot`, the place a hart keeps its table (an `AtomicPtr` stored once at boot with `Release` before the other harts start, read `Relaxed` by its own hart and `Acquire` by the others; the table is never freed)"),
    "kernel/src/census.rs": (2, "LA1 (OD326): the flag that the end-of-run print was made once (`DUMPED`, swapped by whichever hart reaches the exit device first: a panic on one hart and the end on another; and when each saw the expiry)"),
    "klock/src/stats.rs": (6, "the per-hart lock-take counters (KSC1) and longest waits (LOCKWAIT, `Longest`): plain words written by their own hart and read by any other, as a plain load and a plain store, never a read-modify-write (`Longest::reset` stores from another hart, for a self-test after the boot's report: it may lose against a wait recorded at that instant)"),
    "klock/src/epoch.rs": (9, "OSP2, OD276, OD318: the epoch scheme (`Domain`): the global epoch (one `AtomicU64`, moved by a compare-and-swap in `advance`, read `Relaxed` by a pin and a retire and `Acquire` by a reclaim) and each hart's published section (`Part::local`, one `AtomicU64` a hart: 0 outside a section, else the epoch it read at its outermost pin, stored `Relaxed` by a pin followed by a full fence, cleared with `Release` by the unpin, read `Relaxed` by `advance` after its own full fence). The three fences are the scheme's: a retire's fence between the removal and its read of the epoch, a pin's fence between its store and its loads of the table, and `advance`'s fence between its read of the epoch and its look at the participants (store buffering: either the advancing hart sees the pin or the pinned hart's loads see the removal); modelled in `klock/tests/epoch_concurrency.rs` under loom and shuttle with the negative controls `fault-epoch-reclaim-early`, `fault-epoch-no-fence`, `fault-epoch-retire-no-fence`, `fault-epoch-advance-no-fence` and `fault-epoch-ignore-participant`; OD320: `queued`, a copy of each hart's bag length (`Part`, written by its hart inside its own sections, read by it alone with no section) and the total of all bags (`Domain`, added to and taken from with `Relaxed`), the safe point's quick look: a hart's own copy is exact for itself, and the total only decides whether to look further"),
    "klock/src/aslock.rs": (8, "the installed machine hooks of the address-space lock: one pointer, stored once at boot and read with acquire (L17); ORG4: the process's two end words (`killed`, `exit_code`: first code wins by compare-and-swap, stored before the attention bump, read with acquire)"),
    "kernel/src/lockcheck.rs": (10, "the lock-order violation counter, and the watched threads of `debug_stat` 347, 349 and 350 (the OSP7 follow-up: test statistics, set by the suite's call, read on every take of `COLLECTOR` or `AS` while the set is not empty)"),
    "kernel/src/chaos.rs": (11, "the chaos feature's per-hart generator states, enable flag, point mask and delay counter (KT7: test-build diagnostics, no code without the feature); KSC5 (OD279): the per-hart generator table is a `percpu::Table`, sized at boot"),
    "kcore/src/latrace.rs": (27, "the latency trace's per-syscall tables (diagnostics only; moved out of kernel/src/latency.rs so that the accounting is tested on the host; relaxed counters, no ordering is relied on)"),
    "kernel/src/latency.rs": (19, "latency trace counters (diagnostics only; KSC1 added the per-syscall call count and total time); KSC5 (OD279): the per-hart tables are `percpu::Table`s sized at boot"),
    "kernel/src/stalldiag.rs": (21, "the stall report (T324 follow-up): diagnostics only, read and written racily by the harts' idle loops, a heartbeat flag per hart and the console output counts it compares; KSC5 (OD279): the per-hart tables are `percpu::Table`s sized at boot"),
    "kcore/src/quiesce.rs": (16, "MLK1, OD344: `Gate`, the protocol that stops every other hart for the frame ledger's audit: the owner word (taken by compare-and-swap `SeqCst`: one stopper at a time), the hold flag (stored `SeqCst` before the generation is bumped and before the messages are sent, read by each stopped hart in its wait), the generation counter, and each hart's acknowledgement (a `&AtomicU64` the caller owns, stored `SeqCst` by the stopped hart and read by the stopper); the flag and the online flags are both `SeqCst`, so a hart that comes up meanwhile either is asked or stops itself (`park_if_held`); modelled under loom and shuttle by `kcore/tests/quiesce_concurrency.rs`, with the negative controls `fault-quiesce-no-wait` and `fault-quiesce-generation-first`"),
    "kernel/src/quiesce.rs": (4, "MLK1, OD344: the per-hart acknowledgement table of `kcore::quiesce::Gate` (`ACKS`, one `AtomicU64` a hart, sized at boot, stored by the stopped hart and read by the stopper through the gate); the protocol itself is `kcore/src/quiesce.rs`"),
    "kernel/src/pause.rs": (25, "T284 pause detector: OD500: the flag that the watch in force arms no heartbeat (set by a test before the watch, read where an event is armed; no ordering rides on it); each hart's armed deadline (written by that hart only), its sample ring, the heartbeat's end time and the sentinel's length (diagnostics only); OD469: each hart's count of interrupts taken and the times and count of `ran`'s last two stamps and the ring of stops they show, written by that hart only (but `watch`, which forgets every hart's stamps before it measures: a racing stamp is then this measurement's own) (the stamp by a thread, the rest in its trap handler; `SeqCst` for the order between them; a torn stamp excuses nothing); KSC5 (OD279): the tables are `percpu::Table`s, sized at boot; OD501: the process whose threads may stamp (one word, written by 218, read by the 451 trap; a stale read stamps or skips one stamp)"),
    "kernel/src/user/lifecycle.rs": (8, "the number of threads with suspend state (EX1): a copy of the table's size, read with no lock by `thread::block` so that a kernel thread that blocks holding a lock the big lock must not be taken under pays one load; the table itself is under the big lock; and the kernel thread waiting for teardowns (T308: one word, written by the waiter under the big lock and read by a teardown's end under it); OSP7: the number of threads with a register write pending (`PENDING_REGS`, a copy of the table's count written under the big lock with the suspend count, read with no lock by the return to user mode: a thread's own pending write is stored before the thread returns, so the return that must apply it sees it)"),
    "kernel/src/smp.rs": (29, "hart bring-up and IPI flags, the count of test spinners at their spin (T284, `debug_stat` 455), the two counters of instruction-cache synchronisations (PL7), and the lock-exclusion test's deadline (T266); when the last planted hold of a test kernel was due to end (T284, OD509: written by the held hart, read by `debug_stat` 454); the boot hart's ASID width, stored once before the secondaries start and compared by each as it starts (T205 (4)); KSC5 (OD279): the secondary boot stacks' top table (a leaked array of atomics sized at boot) and the rfence order's pointer and length; DL10: the count of remote TLB fences asked of the firmware (`REMOTE_FENCES`, `debug_stat` 481, a `Relaxed` statistic), and of a dying space's flushes made with a frozen family locked (`FROZEN_FLUSHES`, `debug_stat` 482, a `Relaxed` statistic)"),
    "kernel/src/arch/riscv64/iommu.rs": (22, "the IOMMU's on flag (set once at boot after the directory denies every device, read by `build_windows`) and its counters (IOMMU-SPEC 7.3: faults, dropped lines, overflows, the last fault, fence timeouts; the commands are the store's, under the lock; statistics read by `debug_stat` 150 to 157); `Direct` reads and writes the directory and the tables as `AtomicU64` words because the IOMMU reads them while the kernel writes them; the queues and the directory themselves are under the IOMMU lock (class Iommu); `UNFINISHED` (IOMMU6), a destruction begun and not ended as last seen by the store: written only under the IOMMU lock (by a last-handle close, and by `drain` after it settled the destructions), read with no lock by `drain`'s fast path; a stale true costs one settle, and a close's own write of true cannot be overtaken by a stale false because both writes are made under the lock"),
    "kernel/src/arch/riscv64/aia.rs": (37, "interrupt controller statistics (taken, misrouted, no route, the top identity, moves, and IOMMU7's vector notices taken and fired), IOMMU7's flag that a vector has work for the next lock-free drain (a charge due or an entry to rewrite), the per-file work flags and the file-to-hart and hart-to-file maps sized at boot (IOMMU4: written once by `init_hart`, read on the claim path without the lock), and the debug flag that catches a nested open of the route table; the route table itself is under the object lock; KSC5 (OD279): the file-of-hart table is a `percpu::Table`, sized at boot; OD320: `UNPLACED`, the count of vectors waiting for placement as the last section over the table left it (stored `Release` at the end of every section under the object lock, read `Acquire` with no lock by `first_wait`)"),
    "kernel/src/thread.rs": (94, "OLF4: the test kernels' pinned probe thread of `debug_stat` 380 (`PIN_PROBE`, its id, and `PIN_PROBE_END`, the word that ends it: `SeqCst`, the end stored before the wake); scheduler ready flags, the debug watchdog tick's off switch (`WD_TICK_OFF`: one relaxed flag, set by a test of a timer arm), wake statistics (OSP4: the waits whose registration found the predicate met, and the runs of them that fell back to a poll, `debug_stat` 335 and 336), the watchdog's per-hart sample times and the stack-budget record (KT13: the high water, the first offender's use, its id and its name as two words, the exempt thread); and the count of donations the graph refused (L22); and the flag that lets one `hart_set_online` call run at a time (IOMMU4); and the time the scheduler was built, written once by `init` (T168 (3)); KSC5 (OD279): the watchdog's per-hart tables are `percpu::Table`s sized at boot; TTB1 (OD315 (8)): the thread record's atomics (`ThreadRec`: its process id mirror, observer record, the two FP copy addresses, the four words of the display name and the joiner's id, each single-writer or `Relaxed`/`SeqCst` as stated on the field) and the thread table's pointer (`TAB`, stored once by `init`); TTB3 (OD351): the count of user parts that have not left (`USER_PARTS`, the backstop's thread count: added at the spawn, taken off at the thread's leave); ORG1: the thread's dying list (`dying`, three words only its own hart reads and writes, installed into the registry for a section and taken back at its end) and its `paying` flag (set while the thread pays the list, so a nested payer returns at once); and the count of the threads paying a list now (`PAYING`: `SeqCst`, added at `paying_enter` and taken off at `paying_leave`, read by `collector::busy`: a cleanup runs with no lock held after its body was counted ended); IPF2: the pointer to the ports' block hooks (`PORT_HOOKS`, stored once with `Release` at boot, read with `Acquire`); STR14: the table of hold nodes' pointer (`HOLDS`, stored once by `init` with `Release`, read with `Acquire`); the thread record's `hart_section` flag, debug builds only, written and read by the thread itself (`hold_hart_section`, asserted at every block point); HR2: debug builds only, the record's `holds` byte (what the thread holds of what it is charged for once, and that it has given the charge back: written and read by the thread itself, `assert_holds_one`) and the count of threads that have given their charge back with its high water (`UNCHARGED`, `UNCHARGED_PEAK`, `Relaxed`, `debug_stat` 457: they decide nothing); T284: the thread record's `last_in`, debug builds only (the last switch to the thread, `Relaxed`, written by the switching hart and read by `exited_thread_runs_again`)"),
    "kernel/src/arch/riscv64/timer.rs": (6, "the clock's zero (the counter value at the first tick), and the counter's frequency and fixed-point multiplier (PL4b), set once at boot and read by `now_ns`"),
    "kernel/src/user/dying.rs": (18, "the record of processes on their way out (T278): the slots in use, their peak and the processes recorded since boot (`debug_stat` 388 and 389, statistics, `Relaxed`);  per slot the pid, the first note's tick, the tick it left the table and the stage, and the pointer to the table of them, one slot for each address-space cell (KLIM8); a lock-free diagnostic, read only by leak reports"),
    "kernel/src/user/wake.rs": (10, "diagnostic counters and the deferred-reap flag (the deferred-reap flag, the user-mode counters and the exit-cycle record: the part of the old user.rs that wakes and cleans up); OSP7: the count of the notifies that took no lock (`QUIET_NOTIFIES`, `debug_stat` 345, `Relaxed`)"),
    "kernel/src/user/mod.rs": (27, "OLF1: `SHARED`, the address of a leaked share of `ksys::Shared` (stored once with `Release` by `fresh_state`, read with `Acquire`), by which a process or thread call reaches the process table with no lock; ORG4: `ROOT_JOB`, the address of a leaked copy of the root job's object id (stored once with `Release` by `fresh_state`, read with `Acquire` by the collector's root step with no lock), `KTABLE`, the address of the kernel's own handle table (stored once with `Release` by `fresh_state`, read with `Acquire`, so a kernel thread's wait reads its end's signals with no lock), `REGISTRY`, the address of the leaked share of the registry (stored once with `Release` by `fresh_state`, read with `Acquire` by `registry()`, so a call reaches the registry with no lock), and `REPORTED_PASS`/`REPORTED_FAIL`, the self-test verdict counts (`debug_stat` 366/367) that the user state held; OSP5 item 4: `IRQ_OWNERS`, the address of the interrupt sources' owner words (`kcore::irqown`), stored once with `Release` by `fresh_state` and read with `Acquire` by `irq_fired`; OSP4 phase 2: `OBJ_SHARED`, the address of the registry's shared part, stored once with `Release` by `fresh_state` and read with `Acquire`; diagnostic counters and the deferred-reap flag; `USER_READY`: the user state exists, looked at before anything touches it (L20); OSP4: `OBJ_CELLS`, the address of the kernel's store of object slots, stored once with `Release` by `fresh_state` and read with `Acquire`"),
    "kernel/src/user/trap.rs": (22, "OMM4: the thread whose `vmo_commit` the forced refusal refused last (`FORCED_REFUSAL`, test kernels: one store by its own call, one swap by its own refusal's help check, `Relaxed`), so that refusal does not help the drain; OMM3: the thread whose next `vmo_commit` is refused for want of memory (`COMMIT_NO_MEMORY`, `debug_stat` 375, test kernels: one store by the armer, one compare-and-swap by the thread's own call, `Relaxed`); `DTB_VMO` and `DTB_LEN` (ODV3: the retained device tree's VMO and length, written once at boot, the length last and release-stored, read with no lock by `resource_dtb`), diagnostic counters (the calls the full path made again after a hot call slept and fell back, `debug_stat` 356; the futex waits that slept on the quiet path, 358, TTB3) and the deferred-reap flag (the attention epoch of L12b became each process's attention word in `AsCell`, KSC2); the pointer to the allocator's published generation (L19), set once at boot; the count of the old `clock_get` and `port_wait` numbers the kernel refuses (T313: a test reads it to see that the library's clock does not enter the kernel, whose old number is refused); VID1: `DTB_UID`, the uid of the boot DTB's VMO beside `DTB_VMO`, stored once at boot (`Relaxed`, as `DTB_VMO` is) and read by the trap path's resolution of the DTB's region"),
    "kernel/src/arch/riscv64/trap.rs": (18, "the expected-fault test hook and its log words, and the per-hart stale-page retry word (T241), and the count of interrupts taken inside a syscall window (T206, a statistic), and the kernel-stack window's two bounds (OD293: written once at boot on the boot hart before any stack of the window is in use, read by the trap entry's guard test); KSC5 (OD279): the per-hart stale-page retry word is a `percpu::Table`, sized at boot"),
    "kernel/src/kstack.rs": (20, "MLK4, OD349: the set's free count and mark as of the last change (`FREE_LEN`, `KEEP`, `Relaxed`, written under the slot lock, read by the idle loop as hints with the harts' cached slots); the kernel-stack window's base and slot count (OD293: written once at boot by `init` on the boot hart before any slot is made, read with no lock afterwards); the mapped slots' mirror for the frame ledger's audit (T294, T303: set under the kernel table lock in the section that maps or frees the frames it counts, read by the audit under the same lock) and the count of kernel stacks in use, which sizes the allocator's reserve for the allocations that cannot fail (KT9); the poison self-test's catch (T164: test kernels only, armed by that one test); the flag that a trim is wanted (T303: set under the slot lock after every change of the free list, read with no lock by the idle loop, which then takes the lock: a stale value costs one look or one idle pass)"),
    "kernel/src/heap.rs": (69, "the commit's refusals of the heap (T255, OD227: when a charge was last cut short, the charges an allocation made and the top-ups refused; statistics and a back-off hint, read by `debug_stat` 234 and 235); the takes of `HEAP` made inside an account path (LGS2, OD341: `debug_stat` 354, which must stay 0) and the flag that lets one hart settle the headroom at a time (`REBALANCING`, LGS2: the account itself is the machine's, `kcore::heapacct::AtomicHeapAccount`, with no mirror here); OD228: the frames taken for promised builds and those not paid from the promise (`debug_stat` 261 and 262, OD229) and whether the promised part moved since a section end last set it; the readiness flag (the early-boot arena is done); the inline-refill and refused-small-request counters (`debug_stat` 251, 252); the largest request and the runs asked for by order (`debug_stat` 255, 256); the refused-free counter, and the fault-alloc test hook (armed thread, fail-at, count, fired, exempt thread, persistent mode: test builds only; WN2: `AT_PARK`, the thread `debug_stat` 209 arms at its next park of a call, taken by one compare-and-swap: test builds only; WN3: `FULL_PATH`, which sends hot calls to the full path, `AT_WAIT_HALF`, the thread armed at its next wait half, and `SECTIONS_MADE`, a count of the sections made: test builds only; WN5: `NO_SECTION`, the thread whose calls find no section at entry: test builds only; WN6: `AT_CALL_WAKE`, the thread `debug_stat` 449 arms at its next `channel_call` wake, taken by one compare-and-swap: test builds only); `AT_PARKED`, the thread `debug_stat` 450 arms at its next parked wait (`CallCx::park`), taken by one compare-and-swap: test builds only; `SPAWN_STALE` and `SPAWN_STALE_BY`, the handle the arming thread's next spawn closes before a stale round (453 too: test builds only; HR2: `REAP_BY` and `REAP_NTH`, which leave a pending reap of a dead peer to a call of the armed thread's that holds a section (`debug_stat` 454: test builds only)"),
    "kernel/src/kmem.rs": (64, "AVR6, test kernels only: the frames `debug_stat` 399 holds (`HELD`, their numbers plus one, and `HELD_COUNT`: `SeqCst`, written by the one test thread that holds and gives them back, read by nothing else); MLK4, OD349: the frame records' index as the heap's run caches reach it with no lock (`RECORD_INDEX`, an `AtomicPtr` stored once by `init` with `Release` before any hart but the boot hart runs, read with `Acquire` by `record_of`, never freed); MLK2, OD346: the leaf's free frames as of the last take of `PALLOC` (`LEAF_FREE`, stored `Release` under the lock after every change, read `Acquire` with no lock by `FrameSource::free_count`); LGS2, OD341: the machine's state pointer (`MACHINE`, an `AtomicPtr` stored once by `init` with `Release` before anything charges, read with `Acquire` by `machine`), the commit counter's cells and merging words as the kernel gives them (`KernelHarts`: each hart's `PerHart::commit_stock` and `commit_merging`), and the swap maps' store (`KernelStore`: per place an `AtomicPtr` to the map's box, put at an attach, read under a use of the area, taken out by the reaper once the area's last use is gone, `kcore::swapmap`, KLIM7); JBO1: the job heads' pointer (`JOB_HEADS`, an `AtomicPtr` stored once by `init` with `Release` before any job exists, read with `Acquire` by `job_heads`); the class-N reserve in frames and what the heap drew from it (T271 PR B, OD223: written under `PALLOC` with the leaf's floor, read as hints and by `debug_stat` 240); `FRAMES_TIGHT` and its two marks and rises (T255, FC1, T271: the flag is written only under `PALLOC` as its guard is released, from the leaf's free count, and read without it as a hint; the marks are set once by the frame ledger's `init`); the hart frame-cache flushes under way and begun or ended (a count and a generation, T255; T294: the frame ledger's audit waits them out), and the active-table bookkeeping counters, and the PI futex's lock word read and compare-and-swapped through the direct map (L23); the kernel page table's root, set once at boot (T224); T311: the waits for JOBS and FRAME by the memory sections, and those in faults' sections (debug_stat 266 to 269), counters only; each hart's section view's and frame guard's claim flag (`SECTION_MM`, `PLAIN_MM`, set and cleared by that hart's own section or guard, a panic on a second claim) and its frame operation's slot (`OP_HELD`: a depth and the saved interrupt state, touched only by its own hart with interrupts off); LGS3, OD342: the job ledger's pointer (`LEDGER`, an `AtomicPtr` stored once by `init` with `Release` before anything reaches a job, read with `Acquire` by `ledger`, never freed), the ledger's gate flag (`AUDIT`: stored `SeqCst` by the frame ledger's audit, which then reads every hart's `ledger_open`; an entering hart stores its count and then reads the flag, `SeqCst`: one of the two sees the other) and the per-job lock take counts of `debug_stat` 355 (`JOB_TAKES`, one per job slot, `Relaxed` statistics)"),
    "kernel/src/user/waits.rs": (7, "ORG4: `NEXT_CALL`, the next call number of a `channel_call` (U13: a call id need only be unique, a `fetch_add` with `Relaxed`; the hot calls' own range has the top bit set); the futex table's pointer (`FUTEX`, an `AtomicPtr` to the boot's leaked table of buckets, stored once by `init_futex_buckets`); see `kcore::futex`"),
    "kernel/src/dtb.rs": (23, "the device tree's address and length, set once at boot (PL4a), the boot-argument and device-tree flags, and where the /chosen properties the kernel reads after boot lie in the blob, found once at boot (T289); the harts' cache-block sizes, read from the tree once at boot (T261 B1); the pointer to the tree the early boot parsed once and keeps (T340)"),
    "kernel/src/user/spaceop.rs": (17, "NR5, OD419: `SPACEOP_LINKED` and `SPACEOP_JOINS`, the counters `debug_stat` 420 and 421 read (the sleepers on an address space's operations now, the joins since boot), changed under the space's `AS` lock and read with none; NR6: `REPLACE_CALLS` and `REPLACE_PASSES`, `debug_stat` 429 and 430, one add each when a REPLACE call ends, in test kernels only (the production kernel has none); the two `PauseHook`s (`OPS_PAUSE`, `WALK_PAUSE`: who is armed, the count paused, the release; `debug_stat` 431 to 437), the suite's ways to make an order certain, read and written only by a thread a test armed and by the test, compiled out of the production kernel"),
    "kernel/src/user/fence.rs": (5, "T335 C, OD284: `WALKS_ENDED`, read in the join's hold of the family's lock and after a sleeper is woken, to tell an ended walk from one still running; `thread::DONATIONS_REFUSED`, counting a lend the graph refused; OMM2: `FENCE_LINKED` and `FENCE_JOINS`, the counters `debug_stat` 373 and 374 read (the sleepers linked now, the joins since boot), changed under a family's lock and read with none"),
    "kernel/src/user/syslib.rs": (6, "OLF1: `LIB`, the built library's address, stored once with `Release` by the boot loader's first build and loaded with `Acquire` by every later start with no lock (the `Lib` is leaked and never written again). T261 B2: the direct-map address of the data page's `harts_online` word, set once when the page is built, and the word itself, stored with one aligned atomic store each time a hart goes offline or comes back (user mode reads the old or the new count)"),
    "kernel/src/arch/riscv64/fp.rs": (11, "the vector register length, read once on the boot hart (PL2); the statistics `QUIET_LOADS` and `LOCKED_RETURNS` (`debug_stat` 337 and 338: counters, `Relaxed`); the claim cells' `swap` and `compare_exchange` (OSP4 part 3, modelled in `kcore/tests/fp_claim_concurrency.rs`); OSP7: the count of the trap entries whose FP or vector state took the slow way (`SLOW_SAVES`, `debug_stat` 343, `Relaxed`); OLF2: the token counters (`TOKENS`, `VTOKENS`, atomics of `kcore::fp::Tokens`: no lock orders the saves of two threads now) and `RECORDS`, the count of threads' records (the leak check), all statistics or unique-number sources, `Relaxed`"),
    "kernel/src/entropy.rs": (8, "whether the pool was keyed from a real seed, its first output for the boot tests (HD1), and the test-build flag `aslr=off` (HD2)"),
    "kernel/src/arch/riscv64/sbi.rs": (8, "whether the firmware has the debug console extension, probed once; the count of calls to the IPI extension (stays 0, PL6); KSC5 (OD279): the order of the harts for the remote fences (a pointer and a length, written once per started hart at boot and read by the fence paths)"),
    "kernel/src/console.rs": (14, "the count of outermost UART lock takes (a diagnostic for the stall report, kernel/src/stalldiag.rs) (written under the UART lock, read by anyone), and the console's panic flag and line state, the lock-broken flag that stops other harts' output after a panic (KT14), and the UART's address, the firmware-console switch and its two counters (PL5b)"),
    "kernel/src/arch/riscv64/finisher.rs": (3, "the test device's address from the device tree, set once at boot (PL5b)"),
    "kernel/src/interactive.rs": (4, "the interactive build's input flags"),
    "kernel/src/sched_tests.rs": (87, "self-test flags and counters (the deep-recursion test of KT13 adds the use it measured; L1 adds the probe's 99th percentile; T284 the probe's re-sampling record; the rescuer and waker flags of wake_before_block_is_not_lost; OD511: the stamp of its counted wake and whether it counted); TTB1: the test queue's flag, ids, head and tail (a FIFO of thread ids behind a spin flag taken with interrupts off, replacing the kernel's own test queues) and its next-queue counter; the sharing hogs' last runner, turn count and waiter"),
    "kernel/src/smp_tests.rs": (92, "a hart going offline with a pin held: its held flag and drop count; X7: the drain test's sleeper, its due time and whether it ran, whether the test was too late or no interrupt came, what the drain returned with, two flags, and the count it gave back; LOCKWAIT: the longest-lock-wait test's held flag, the taker's hart, its gave-up flag and the class it saw change; LA1: `census_path_survives_a_switch`'s two counters (wakes that found another thread's tag, rounds done) and `census_reap_has_its_own_path`'s two flags (stop, the mortal ran); self-test flags and counters (PM1: the offline test's tick counter; T265: the process churn's rounds and first bad round; T266: the exclusion test's per-hart counts, the churn watch's phase, stop flag and last lock takes; T303: the trimmed-stack test's address, round, sibling's state and last value read; OF2: the CPU-timer test's per-hart figures read at the expiry, its stop and watch flags and the expiry count it starts from; T385: its spinners' longest gaps between looks at the clock, a per-hart array; its spinners' started flags, another; the clock at which each saw the expiry, a third); KSC5 (OD279): the per-hart flags and counts are `percpu::Table`s sized at boot; T231: the light pair's two place-reports (and the type of each), its go flag and the wait figure"),
    "kcore/src/backstop.rs": (8, "OLF1: the stocks' pending mark, so that a drain cannot miss a batch that is reserved and not yet in a stock (loom: backstop_concurrency); OLF1: an exact ceiling with a per-hart stock: the units out, added only by a compare-and-swap that refuses past the limit, and one stock word per hart, taken by its hart and swapped to 0 by a drain (backstop_model, backstop_concurrency)"),
    "kcore/src/idxstack.rs": (6, "OLF1: the free-slot stack of the address-space cells' pool: a head of the top slot and a count of changes in one compare-and-swap word, against ABA, and each slot's next (the scheme of cpuclock::ClockTable, T335 F)"),
    "kcore/src/procstate.rs": (16, "OLF1: `owed`, the teardown a kill left to the start that was in flight when it lost: set by the step that ends the process, taken by `swap` (proc_state_model `a_failed_start_against_a_kill`); OLF1: a process's lifecycle words (state, the kill and exit marks, stopped, the thread count): the state moves only by compare-and-swap, the marks are first code wins, the count is stored under PROC and read with no lock (proc_state_model)"),
    "kcore/src/cpuclock.rs": (18, "the processes' CPU clocks (OF2, OD268, TM3; T335 F, OD287: and a free list of the slots, `free_head` (the top slot and a count of changes in one compare-and-swap word, against ABA) and each record's `next` (the slot below it on the list), so a slot is handed out and taken back with no lock and no scan, tested in `kcore/tests/cpu_clock_concurrency.rs` with the negative control `fault-clock-pop-aba`): a table of records, each a generation, an in-use flag, the CPU time the process's threads have run, the earliest alarm and the count of its threads, a count of the scheduler records that carry the tag (`refs`, so that a freed record is held until a killed thread can no longer charge it; the state and generation of a slot are one word), plus a table-wide count of armed alarms (`armed`, so that the scheduler asks one word whether any process clock needs every hart's accounts brought up to date): the scheduler's charge adds to the total with no lock (one add per charge of a thread of the process) and reads the alarm; the total, the alarm and `armed` are SeqCst because a deadline crossed between the timer table's read of the clock and its store of the alarm must be seen by one of the two sides (the charge sees the alarm or the table sees the total); the timer table, under the object lock, sets the alarm and allocates and frees records; the scheduler's behaviour with them is tested in `kcore/tests/cpu_clock_model.rs`"),
}
ATOMIC_RE = re.compile(r"\bAtomic(?:U8|U16|U32|U64|Usize|Bool|I8|I16|I32|I64|Isize|Ptr)\b")


def check_atomics():
    """C5: no new atomics outside the audited layer (KT4)."""
    out = []
    for crate in ("kernel", "kcore", "kshared", "klock", "abi"):
        for d, _, files in os.walk(os.path.join(ROOT, crate, "src")):
            for f in files:
                if not f.endswith(".rs"):
                    continue
                rel = os.path.relpath(os.path.join(d, f), ROOT)
                n = 0
                for line in open(os.path.join(d, f)):
                    if not line.lstrip().startswith("//"):
                        n += len(ATOMIC_RE.findall(line.split("//")[0]))
                if n == 0:
                    continue
                allowed = ATOMICS.get(rel)
                if allowed is None:
                    out.append(f"C5: {rel} uses {n} atomic type(s) and is not in the audited allow-list (scripts/check_docs.py ATOMICS)")
                elif n > allowed[0]:
                    out.append(f"C5: {rel} uses {n} atomic types, the audited count is {allowed[0]} ({allowed[1]}): add them to the audited layer or raise the count with a reason")
    return out


# KT9 (T177, T246): class N, the allocations that cannot be refused because nobody could be told, run in `heap::nofail(..)`. The class cannot grow
# silently: a new use is a new row here, with the reason.
NOFAIL = {
    "kernel/src/user/call.rs": (5, "T417: `ending_section`'s room for removed-handle notes when the call's whole room is refused; OLF3: the section of work that cannot be refused (`ending_section`: a thread's end, a teardown's step, a payment), small and made from the class-N reserve when the hart has no spare; ORG4: the call's end (`call_end`; the list of the references it owes too): the bindings of the removed handles ended and the destructions paid, work that cannot be refused because the call that began it has answered (as `hot.rs`'s `finish_full` did under `OBJ0`)"),
    "kernel/src/user/pagers.rs": (3, "AVR2: a read request's completion raises READABLE (`read_request_done`: the room of its `Answer` and the wakes it collected, made after the request's `OBJ`, as `kernel_write`'s: a completion nobody could announce would leave its waiter asleep for ever, so the answer's room is the kernel's own and the wakes cannot be refused); OMM1: the scheduler's: the wakes the kernel's own channel write collected (the reader of a pager's request channel), made after the pair's locks (a wake cannot be refused, as `wake.rs`'s); AVR1: the request's staging (its bytes and the write's answer), a kernel-made 40-byte request the full path of a pager's channel must never refuse for want of heap: the refusals of the write are a full queue and a closed peer only (`kcore/tests/pager_request_write.rs`)"),
    "kernel/src/user/collector.rs": (1, "the scheduler's: the wakes a unit's answer collected, made after the collector's lock is let go (a wake cannot be refused, as `wake.rs`'s)"),
    "kernel/src/user/hot.rs": (4, "the scheduler's: the wakes a hot call's answer collected and the owed records' wakes, made after its locks (a wake cannot be refused, as `wake.rs`'s), and the same wakes of `finish_without_cx` (a call that could get no section while its process is killed: the destructions it begins wake what observes them); HR1: the wake of a writer the hot read's take made, before a long copy's preemption points; HR2: the room of a hot answer made again after `finish_full` (`refit`: its buffers went to the hart before the section was taken, and another thread may have them now): the call may go on over the answer, and a reference a failed copy could not give back has to have its place"),
    "kernel/src/thread.rs": (3, "the scheduler's spawn tail and the kernel thread registration; and `boxed`, the registration's own table node, made by the caller so that no frame of the spawn path holds a thread record by value (KT13): the same allocation, moved"),
    "kernel/src/user/wake.rs": (2, "the scheduler's: the wakes of a list of threads (a wake cannot be refused), and the owed records of a section's own answer, woken at its end"),
}


# OD227 point 7 (T271 PR B): the `heap::transient(` sites per file, each a buffer of one call that may be a run above the stated order (a debug
# kernel panics at one outside such a scope): a new one needs a row and a reason, so a table that grows as one block cannot hide in one.
TRANSIENT = {
    "kernel/src/user/loader.rs": (1, "a static-PIE segment's copy for its relocations, as long as the segment"),
    "kernel/src/user/stream.rs": (3, "a stream transfer's chunk, at most 64 KiB (`abi::stream::CHUNK`): the gathered bytes of a write and the bytes a read holds before they are copied out, made once for the call"),
    "kernel/src/user/hot.rs": (1, "IPK3: a vectored socket call's iovec (at most 1,024 segments, 16 KiB), read once from the caller's memory"),
    "kernel/src/user/trap.rs": (5, "a user buffer copied in in pieces (as long as the call asked), the device tree's scrubbed copy, and (IPK3) a vectored socket write's iovec (at most 16 KiB) and its gathered bytes (at most 64 KiB, the call's total), and (OQ4) the one word of the handle a staged vectored write carries (8 bytes, made once for the call)"),
    "kernel/src/selftest.rs": (1, "the 8 MiB run of the large-allocation self-test"),
    "kernel/src/user/mod.rs": (1, "the epoch domain's per-hart bags (OSP3), made once at boot and never grown: one fixed ring of 4096 items per hart"),
    "kernel/src/user_tests.rs": (1, "the ABI-note test's copies of the crash image"),
}


def count_sites(needle, table, tag, what):
    """The number of `needle` sites per file under kernel/src is the audited one in `table`."""
    out = []
    seen = {}
    for d, _, files in os.walk(os.path.join(ROOT, "kernel", "src")):
        for f in files:
            if not f.endswith(".rs"):
                continue
            rel = os.path.relpath(os.path.join(d, f), ROOT)
            n = sum(l.split("//")[0].count(needle) for l in open(os.path.join(d, f)) if not l.lstrip().startswith("//"))
            if n and not (needle == "heap::transient(" and rel == "kernel/src/heap.rs"):
                seen[rel] = n
    for rel, n in sorted(seen.items()):
        want = table.get(rel)
        if want is None or want[0] != n:
            out.append(f"{tag}: {rel} has {n} {needle[:-1]} site(s), the audited count is {want[0] if want else 0}: {what}")
    for rel in table:
        if rel not in seen:
            out.append(f"{tag}: {rel} is listed but has no {needle[:-1]} site")
    return out


# The counts above find the sites by their path, so the two scopes are never imported by name nor the heap module renamed (a bare
# `transient(` would not be counted).
SCOPE_IMPORT_RE = re.compile(r"\buse\s+(?:crate|super)::(?:[a-z_]+::)*heap\s*(?:as\b|::\s*(?:\{[^}]*\b(?:nofail|transient)\b|(?:nofail|transient)\b))")


def check_scope_imports():
    out = []
    for d, _, files in os.walk(os.path.join(ROOT, "kernel", "src")):
        for f in files:
            if f.endswith(".rs"):
                text = open(os.path.join(d, f)).read()
                for m in SCOPE_IMPORT_RE.finditer(text):
                    rel = os.path.relpath(os.path.join(d, f), ROOT)
                    out.append(f"OD227: {rel} imports a heap scope by name or renames the heap module ({m.group(0)!r}): call `heap::nofail(` and `heap::transient(` by that path, so their sites are counted")
    return out


# HR1 (OD499, INVARIANTS C3b): a wake that was collected is made before the next preemption point. A function that holds a call's context takes it with
# `cx.window()`, which makes them first. A raw `irq::window()` or `slice_point()` in kernel/src is for code where no answer with wakes on it can be live, or
# whose caller made them: the count per file is the audited one, so a new one is looked at. It is a count of those two names, not a proof: a renamed import, a
# swap inside one file and the other points a thread stops at (`switch_point`, `preempt_point`, a sleep) pass it; the debug kernel's check covers those on the
# paths a test drives.
WINDOW_RE = re.compile(r"\birq::window\b|(?<!fn )\bslice_point\b(?=\()")
WINDOWS = {
    "kernel/src/arch/riscv64/iommu.rs": (1, "the IOMMU builder's `relax`: a domain's create, map, grant and end collect no wake before it (by reading)"),
    "kernel/src/deferred.rs": (3, "the deferred workers, between two units; no call's answer"),
    "kernel/src/kmem.rs": (1, "`LazyJobs::step_point`: the ledger's long walks (swap maps, job walks); the one caller after a wake drains first (`ipc.rs` `before_step`)"),
    "kernel/src/ledger.rs": (1, "`debug_stat` 230's wait for a still moment"),
    "kernel/src/vmofam.rs": (2, "the family drain (`help_drain`, the memory worker): run after the call's wakes are made (`wake_own`), or with no call"),
    "kernel/src/user/call.rs": (3, "`CallCx::window` itself; a section taken before the call collected anything; `pay`'s slice, whose step made its wakes"),
    "kernel/src/user/calls.rs": (7, "the range walks, which run over a session with no call answer; `slice_point` itself"),
    "kernel/src/user/collector.rs": (2, "the collector: every unit's wakes are made in its own section"),
    "kernel/src/user/hot.rs": (3, "the copy loops: their callers make the take's wakes first (`wake_before_copy`)"),
    "kernel/src/user/jobcalls.rs": (3, "walks of the job tree, which collect no wake"),
    "kernel/src/user/lifecycle.rs": (15, "teardown: every slice's wakes are made in its own section (`with_section`, `cpu_subject_gone`); after the teardown\'s drain of the epoch bag, no call\'s wakes"),
    "kernel/src/user/pagers.rs": (2, "between two steps, each made in its own section"),
    "kernel/src/user/spaceop.rs": (3, "the space operation's waits: no call answer is live"),
    "kernel/src/user/stream.rs": (7, "the stream steps: no call answer is live between them"),
    "kernel/src/user/trap.rs": (9, "copies and retries: a take's wakes are made before the copy (`wake_before_waiting`), a retry's by the step before"),
    "kernel/src/user/waits.rs": (3, "waits, reached after `wake_before_waiting`"),
    "kernel/src/user/wake.rs": (2, "the wake paths, each batch drained before its window"),
}


def window_problems(files, table):
    """`files`: {path: text}. The raw preemption points per file are the audited ones (HR1)."""
    out = []
    seen = {}
    for rel, text in files.items():
        n = sum(len(WINDOW_RE.findall(l.split("//")[0])) for l in text.split("\n"))
        if n:
            seen[rel] = n
    for rel in sorted(set(seen) | set(table)):
        have, want = seen.get(rel, 0), table.get(rel, (0, ""))[0]
        if have != want:
            out.append(f"HR1: {rel} has {have} raw preemption point(s), the audited count is {want}: in a function that holds a call's context use "
                       "`cx.window()` (it makes the collected wakes first); a raw one needs a row in scripts/check_docs.py WINDOWS saying why no wake can be owed there")
    return out


def check_windows():
    files = {}
    for d, _, names in os.walk(os.path.join(ROOT, "kernel", "src")):
        for f in names:
            rel = os.path.relpath(os.path.join(d, f), ROOT)
            # (irq.rs defines `irq::window`)
            if f.endswith(".rs") and rel != "kernel/src/arch/riscv64/irq.rs":
                files[rel] = read(rel)
    return window_problems(files, WINDOWS)


# HR2 (OD516, INVARIANTS J15): a thread is charged for one section, so every place that takes a full one, or a hot answer's buffers, is listed with the
# reason it cannot be a second. A debug kernel asks it at each take; the count per file makes a new take be looked at. (A count of names, as WINDOWS.)
TAKE_RE = re.compile(
    r"(?<!fn )\b(?:take_section|take_section_beside|ending_section|ending_section_beside|reserve_section|take_answer|take_bufs_back"
    r"|spare_section|new_section|with_section|notify|pay_dying|pay_dying_in|pay_dying_for_test|reap_dead_peers|kernel_call|ktable_close)\("
    r"|CallCx::(?:new|new_with|new_patient|new_patient_with|patient|own_or_patient|kernel|over)\b|\.go_to_full\(|\bcx\.unpark\("
    r"|\b(?:cold_sec|hot_ans)\.take\(|\bcell\.take\(|\.refit\(|\.fit_releases\(|\.fit\(\)|Section::new\b(?!_)")
SECTION_TAKES = {
    "kernel/src/interactive.rs": (2, "a kernel thread's closes (`ktable_close`), with no call of its own"),
    "kernel/src/smp_tests.rs": (1, "a kernel test's payment (`pay_dying_for_test`), holding none"),
    "kernel/src/user_tests.rs": (1, "a kernel test thread's close, with no call of its own"),
    "kernel/src/user/call.rs": (21, "the takes themselves (`take_section`, `ending_section`, their `_beside` forms, `spare_section` and `new_section` under them, the reserve) and the constructors over them: `new` and `kernel` at a call's start, holding none; `go_to_full` and `unpark` from the thread's own section; `new_with` beside a hot answer's buffers, interrupts off to their give back; `with_section`, beside whatever the thread holds, interrupts off from take to give back unless its closure opens a window (`cpu_subject_gone`, reached only with nothing held); `own_or_patient` and `new_patient` through the strict `new`; `end_section`'s `notify` after it gave its section back (`go_to_full` passes the new one and gets `notify_on`)"),
    "kernel/src/user/collector.rs": (5, "the collector thread's payment and `notify` between units, holding none; a sweep's `with_section` (a `debug_stat`), irq off throughout. A helping call uses `help` on its own section; a unit's answer is fitted (`fit`) holding none, or beside a helper's section with interrupts off (asserted)"),
    "kernel/src/user/hot.rs": (16, "`take_answer` at a hot call's start and in `end_without_cx`, and `take_bufs_back` after a sleep or after `finish_full`'s call has ended: no section; `finish_full`'s `new_with` and `new_patient_with` hand the buffers over with the take; `own_or_patient` after a wait, and the two `notify`, with no context held; `refit` of an answer (taken, after a sleep) and `fit_releases` (before a call's record is ended) holding no full section, noted to the debug kernel"),
    "kernel/src/user/kobjects.rs": (15, "a kernel thread's operations on the kernel's table: `kernel_call` and `CallCx::kernel` at their start, `ktable_close` and its `with_section` and `notify` with no context held"),
    "kernel/src/user/lifecycle.rs": (15, "a thread's end and a teardown: no call context; an ending thread's `leave_set` and `teardown_end` run with interrupts off from the credit to the exit; `with_section` sections are one at a time, irq off but for `cpu_subject_gone`'s window between batches of timers (`leave`, `teardown_take`), where the one section is all the thread holds; `pay_dying`, `reap_dead_peers` and `notify` between them"),
    "kernel/src/user/loader.rs": (1, "the loader's kernel call, at its start"),
    "kernel/src/user/timers.rs": (5, "the kernel's own timer operations (`kernel_call`, `ktable_close`), from a kernel thread with no context"),
    "kernel/src/user/trap.rs": (9, "a system call's and a fault's entry before the call has anything; `unpark` from the own section; `pay_dying` and `notify` only after `call_end`, or with no context (`!memory`)"),
    "kernel/src/user/waits.rs": (1, "a wait on its thread's own section that found a reply with handles (`call_unroomed`)"),
    "kernel/src/user/wake.rs": (10, "`notify` and `reap_dead_peers`: **no caller holds a section** (one that does uses `notify_on` or `pay_on`); the reaps' and a cleanup's `with_section` are beside, irq off; `pay_dying_in` and `pay_dying_for_test`, and their `ending_section`, holding none"),
}


def take_problems(files, table):
    """`files`: {path: text}. The takes of a section or a hot answer's buffers per file are the audited ones (HR2)."""
    out = []
    seen = {}
    for rel, text in files.items():
        n = sum(len(TAKE_RE.findall(l.split("//")[0])) for l in text.split("\n"))
        if n:
            seen[rel] = n
    for rel in sorted(set(seen) | set(table)):
        have, want = seen.get(rel, 0), table.get(rel, (0, ""))[0]
        if have != want:
            out.append(f"HR2: {rel} has {have} take(s) of a call section or a hot answer's buffers, the audited count is {want}: say in "
                       "scripts/check_docs.py SECTION_TAKES why the thread cannot hold one already")
    return out


def check_section_takes():
    files = {}
    for d, _, names in os.walk(os.path.join(ROOT, "kernel", "src")):
        for f in names:
            if f.endswith(".rs"):
                rel = os.path.relpath(os.path.join(d, f), ROOT)
                files[rel] = read(rel)
    return take_problems(files, SECTION_TAKES)


def check_nofail():
    """T177: the number of `heap::nofail(` sites per file is the audited one; OD227: and of `heap::transient(`."""
    return count_sites("heap::nofail(", NOFAIL, "T177", "a new class-N allocation needs a row and a reason (scripts/check_docs.py NOFAIL)") + count_sites(
        "heap::transient(", TRANSIENT, "OD227", "a new buffer above the stated order needs a row and a reason (scripts/check_docs.py TRANSIENT)") + check_scope_imports()


# AR1 (OD143, KERNEL-V1-SPEC 2.6): the architecture boundary. No inline assembly, control-register access, TLB or
# firmware instruction, or RISC-V register name in the kernel outside kernel/src/arch/, nor in ksys, nor in kcore (kcore's
# page-table format is the one exception, AR1c). ARCH_PENDING lists files not yet clean (empty since AR1b; it only shrinks).
ARCH_RE = re.compile(
    r"\b(?:asm|global_asm)!|\bcsr[rwsc]i?\b|\bsfence\b|\becall\b|\bwfi\b|\bsret\b"
    r"|\b(?:satp|sstatus|scause|stvec|sepc|stval|sscratch|stimecmp|sie|sip)\b")
ARCH_PENDING = {
}
ARCH_EXEMPT = {"kcore/src/pagetable.rs"}


def check_arch():
    out = []
    for top in ["kernel/src", "ksys/src", "kcore/src"]:
        for dp, _, fs in os.walk(os.path.join(ROOT, top)):
            for f in fs:
                if not f.endswith(".rs"):
                    continue
                path = os.path.join(dp, f)
                rel = os.path.relpath(path, ROOT)
                if rel.startswith("kernel/src/arch/") or rel in ARCH_EXEMPT:
                    continue
                n = 0
                for line in open(path):
                    code = re.sub(r'feature = "[^"]*"', "", line.split("//", 1)[0])
                    n += len(ARCH_RE.findall(code))
                if n and rel not in ARCH_PENDING:
                    out.append(f"AR1: {rel} names the architecture ({n} places): it belongs under kernel/src/arch/")
                if not n and rel in ARCH_PENDING:
                    out.append(f"AR1: {rel} is clean now: remove it from ARCH_PENDING in scripts/check_docs.py")
    return out


def check_workflows():
    """A plain (unquoted) YAML scalar cannot contain ': '. overnight.yml had one (`run: echo "...: ..."`): GitHub then cannot read the
    whole file, every push shows a red run with no jobs, and `gh workflow run` would fail. No YAML parser is needed for this case."""
    out = []
    wf = os.path.join(ROOT, ".github", "workflows")
    for f in sorted(os.listdir(wf)) if os.path.isdir(wf) else []:
        if not f.endswith(".yml"):
            continue
        for n, line in enumerate(open(os.path.join(wf, f)), 1):
            m = re.match(r"\s*(?:- )?(?:run|name): (.*)$", line)
            if m:
                v = m.group(1).strip()
                if v and v[0] not in "|>'\"[{&*!%@`" and ": " in v.split(" #")[0]:
                    out.append(f"workflows/{f}:{n}: an unquoted value contains ': ' (invalid YAML: GitHub cannot read the file); quote it or use a block scalar")
    return out


# PL4 (KERNEL-V1-SPEC 2.3): nothing in the kernel assumes where RAM is, how big it is, or where the image was loaded; all of it comes from the
# device tree and from the early boot code. The literals below may appear only in test code (the kernel's self-tests and `*_tests.rs`).
RAM_LITERAL_RE = re.compile(r"\bRAM_SIZE\b|\bRAM_BASE\b|\bKERNEL_PHYS\b|\bKERNEL_OFFSET\b|0x8000_0000|0x8000_00|0x80000000|0x8020_0000|0x80200000")


# SFU2 (OD303): every kernel thread the boot makes is a `kcore::kwindow::BootKthread`, whose count is the window's kernel part (`BOOT_THREADS`). Outside
# `thread.rs` and the self-test code, a kernel thread is made by `thread::spawn_boot`/`spawn_boot_clocked` only.
KTHREAD_CALL_RE = re.compile(r"\b(?:thread::)?(?:spawn|spawn_free|spawn_free_clocked|spawn_detached|spawn_detached_on|spawn_on)\(|\bnew_kthread\(")


def boot_kthread_problems(files):
    """`files`: (path relative to the root, text). The self-tests (`*_tests.rs`, `selftest.rs`) and `thread.rs` itself may make threads freely."""
    out = []
    for path, text in files:
        base = os.path.basename(path)
        if base == "thread.rs" or base == "selftest.rs" or base.endswith("_tests.rs"):
            continue
        lines = text.splitlines()
        for n, line in enumerate(lines, 1):
            code = line.split("//", 1)[0]
            if KTHREAD_CALL_RE.search(code) and "SFU2: not a boot thread" not in line and "SFU2: not a boot thread" not in (lines[n - 2] if n > 1 else ""):
                out.append(f"{path}:{n}: makes a kernel thread without a `BootKthread` (`thread::spawn_boot`; kcore/src/kwindow.rs: the window's kernel slots are counted from that list, SFU2, OD303)")
    return out


def check_boot_kthreads():
    files = []
    for dp, _, fs in os.walk(os.path.join(ROOT, "kernel", "src")):
        for f in fs:
            if f.endswith(".rs"):
                path = os.path.join(dp, f)
                files.append((os.path.relpath(path, ROOT), open(path).read()))
    return boot_kthread_problems(files)


def boot_kthread_self_test():
    """Plant a fifth boot thread made the old way: refused; the same call in a self-test file, or through `spawn_boot`, accepted."""
    bad = [("kernel/src/user/x.rs", "    let t = thread::spawn_free(\"fifth\", 5, main, 0);\n"),
           ("kernel/src/x.rs", "    let k = new_kthread(\"x\", f, 0, false);\n"),
           ("kernel/src/x.rs", "    thread::spawn_free_clocked(\"x\", 1, f, 0, c);\n")]
    good = [("kernel/src/smp_tests.rs", "    thread::spawn_free(\"x\", 5, main, 0);\n"),
            ("kernel/src/thread.rs", "    new_kthread(a, b, c, d)\n"),
            ("kernel/src/user/x.rs", "    thread::spawn_boot(BootKthread::Collector, \"c\", 5, main, 0);\n"),
            ("kernel/src/x.rs", "    // thread::spawn_free(\"x\", 5, main, 0) in a comment\n")]
    for f in bad:
        if not boot_kthread_problems([f]):
            raise SystemExit(f"self-test: the boot-thread rule accepts {f[1].strip()}")
    for f in good:
        if boot_kthread_problems([f]):
            raise SystemExit(f"self-test: the boot-thread rule refuses {f[1].strip()}")
    if check_boot_kthreads():
        raise SystemExit("the kernel fails the boot-thread rule: " + "; ".join(check_boot_kthreads()))
    return len(bad) + len(good)


# OSP1 (OD276, T70 section 3): a handle is resolved to its object in one place (`kcore::ipc::resolve`), and the registry is indexed in `kcore::ipc` and
# `kcore::object` only. Everything else asks `kcore::ipc` for what it wants of an object, so the day each object has its own lock the places that take it are
# the ones this check allows. (`self.get(` inside the registry's own `impl` in `observe.rs` and the handle table's own `impl` in `handle.rs` is the type's
# own method, not a receiver the check can name; those two files are part of the type.)
OBJ_ACCESS_RE = re.compile(r"(?<!irq_)(?:handles|ktable|objs|kobjs|reg|registry)\s*\.\s*(?:get|get_mut)\s*\(|\b(?:objects|objects_mut|kernel_handles|kernel_handles_mut|handles_of|handles_of_mut)\s*\([^)]*\)\s*\??\s*\.\s*(?:get|get_mut)\s*\(|\b(?:Registry(?:::<[^>]*>)?|Kobjs|HandleTable)\s*::\s*(?:get|get_mut)\b")
OBJ_ACCESS_HOMES = ("kcore/src/ipc.rs", "kcore/src/object.rs")


def obj_access_problems(files):
    """`files`: (path relative to the root, text). A direct lookup by handle or by object id, outside the two homes, is refused (comments do not count)."""
    out = []
    for path, text in files:
        if path in OBJ_ACCESS_HOMES:
            continue
        code = "\n".join(line.split("//", 1)[0] for line in text.splitlines())
        for m in OBJ_ACCESS_RE.finditer(code):
            n = code.count("\n", 0, m.start()) + 1
            out.append(f"{path}:{n}: `{' '.join(m.group(0).split())}` outside kcore::ipc and kcore::object: resolve the handle with `kcore::ipc::resolve`, or ask kcore::ipc for the object's state (OSP1, OD276)")
    return out


def check_obj_access():
    files = []
    for crate in ("kcore", "ksys", "kernel"):
        for dp, _, fs in os.walk(os.path.join(ROOT, crate, "src")):
            for f in fs:
                if f.endswith(".rs"):
                    path = os.path.join(dp, f)
                    files.append((os.path.relpath(path, ROOT), open(path).read()))
    return obj_access_problems(files)


# OSP3 (OD276, OD319): the ways around a handle table's lock are the host tests' (`Handles::exclusive`, a table nothing else reaches; `HtCell::standalone`, a table
# with a directory of its own). The kernel's calls and `ksys` itself never use them: a table is reached through the lock the kernel took (`ksys::Handles::new`,
# `HtCell::held_mut`), or looked up lock-free (`kcore::hview::Lookup`).
HT_AROUND_RE = re.compile(r"\bHandles\s*::\s*exclusive\b|\bHtCell\s*::\s*standalone\b|\.get_mut\(\)\s*\.\s*(?:insert|close|replace)\b")


def ht_around_problems(files):
    out = []
    for path, text in files:
        if path == "ksys/src/handles.rs":
            continue  # (the definition of `exclusive`)
        code = "\n".join(line.split("//", 1)[0] for line in text.splitlines())
        for m in HT_AROUND_RE.finditer(code):
            n = code.count("\n", 0, m.start()) + 1
            out.append(f"{path}:{n}: `{' '.join(m.group(0).split())}` outside the host tests: a handle table is reached through the lock the kernel took (`ksys::Handles::new`) or looked up lock-free (OSP3, OD319)")
    return out


def check_ht_around():
    files = []
    for crate in ("ksys", "kernel"):
        for dp, _, fs in os.walk(os.path.join(ROOT, crate, "src")):
            for f in fs:
                if f.endswith(".rs"):
                    path = os.path.join(dp, f)
                    files.append((os.path.relpath(path, ROOT), open(path).read()))
    bad = [("ksys/src/x.rs", "    let h = Handles::exclusive(&mut t);\n"), ("kernel/src/user/x.rs", "    HtCell::standalone(0, 8)\n")]
    good = [("ksys/src/x.rs", "    // Handles::exclusive in a comment\n"), ("kernel/src/x.rs", "    let h = ksys::Handles::new(&p.handles);\n")]
    for f in bad:
        if not ht_around_problems([f]):
            raise SystemExit(f"self-test: the handle-table rule accepts {f[1].strip()}")
    for f in good:
        left = ht_around_problems([f])
        if left:
            raise SystemExit(f"self-test: the handle-table rule refuses {f[1].strip()}: {left}")
    return ht_around_problems(files)


def obj_access_self_test():
    """Plant each direct access: refused; the same text in the two homes, in a comment, or through `resolve`, accepted. Then the tree itself."""
    bad = [("ksys/src/x.rs", "    let e = caller.handles.get(h)?;\n"),
           ("ksys/src/x.rs", "    let e = p\n        .handles\n        .get(Handle(1))?;\n"),
           ("kernel/src/user/x.rs", "    match s.objs.get(id) {\n"),
           ("kernel/src/user/x.rs", "    let e = s.ktable.get(t).ok()?;\n"),
           ("kcore/src/y.rs", "    if let Some(o) = reg.get_mut(obj) {\n"),
           ("kcore/src/y.rs", "    let f = Registry::get;\n"),
           ("ksys/src/x.rs", "    let e = us.objects().get(id);\n"),
           ("ksys/src/x.rs", "    let e = us.handles_of(pid)?.get(h);\n"),
           ("ksys/src/x.rs", "    let e = child_handles.get(h);\n"),
           ("ksys/src/x.rs", "    let e = Registry::<KObj>::get(&r, id);\n")]
    good = [("kcore/src/ipc.rs", "    let e = table.get(h)?; reg.get(e.obj);\n"),
            ("kcore/src/object.rs", "    objs.get_mut(id);\n"),
            ("ksys/src/x.rs", "    // handles.get(h) in a comment\n"),
            ("ksys/src/x.rs", "    let r = ipc::resolve(&us.objs, &p.handles, h, None, Rights::empty())?;\n"),
            ("kcore/src/handle.rs", "    let s = self.slots.get(slot)?;\n"),
            ("kernel/src/x.rs", "    let o = s.irq_objs.get(i);\n")]
    for f in bad:
        if not obj_access_problems([f]):
            raise SystemExit(f"self-test: the object-access rule accepts {f[1].strip()}")
    for f in good:
        if obj_access_problems([f]):
            raise SystemExit(f"self-test: the object-access rule refuses {f[1].strip()}")
    left = check_obj_access()
    if left:
        raise SystemExit("the tree fails the object-access rule: " + "; ".join(left))
    return len(bad) + len(good)


def negative_control_problems(makefile):
    """SFU2 (KSC2 review): a negative control (`cargo test ... --features fault-X`, which must FAIL) goes through scripts/neg_control.sh, which builds it first with
    the compiler's output shown. Written as `if cargo test ... >/dev/null 2>&1; then echo 'not caught'`, a feature that no longer compiles reads as a test that failed."""
    out = []
    for n, line in enumerate(makefile.splitlines(), 1):
        if line.lstrip().startswith("#"):
            continue
        if re.search(r"cargo test\b.*--features\s+\S*fault-", line) and "scripts/neg_control.sh" not in line:
            out.append(f"Makefile:{n}: a negative control (cargo test --features fault-...) must run through scripts/neg_control.sh, which builds it first (SFU2)")
        if re.search(r"fault-\S*.*>/dev/null 2>&1", line) and "scripts/neg_control.sh" not in line:
            out.append(f"Makefile:{n}: a fault feature's output goes to /dev/null without the build step of scripts/neg_control.sh (SFU2)")
    return out


def negative_control_self_test():
    """Plant the old shapes: both are refused; the real Makefile and the script's own form are accepted. Then the script itself: a control that does not build is an error."""
    old = "\t@if cargo test -p kcore --features fault-x --test t >/dev/null 2>&1; then echo 'x was not caught'; exit 1; fi\n"
    old2 = "\t@RUSTFLAGS=\"--cfg loom\" cargo test -p kcore --release --features fault-x --test t --no-run >/dev/null 2>&1 || { echo 'x'; exit 1; }; if cargo test -p kcore --features fault-x --test t >/dev/null 2>&1; then echo y; fi\n"
    good = "\t@RUSTFLAGS=\"--cfg loom\" scripts/neg_control.sh 'x was not caught' cargo test -p kcore --features fault-x --test t\n"
    for what, text in {"the old if-form": old, "a build hidden in /dev/null": old2}.items():
        if not negative_control_problems(text):
            raise SystemExit(f"self-test: the negative-control rule accepts {what}")
    if negative_control_problems(good):
        raise SystemExit("self-test: the negative-control rule refuses the script's own form")
    if negative_control_problems(read("Makefile")):
        raise SystemExit("the Makefile fails the negative-control rule: " + "; ".join(negative_control_problems(read("Makefile"))))
    import subprocess
    # a control whose build fails is an error, a control whose test passes is an error, one whose test fails is accepted (the commands are stand-ins)
    script = os.path.join(ROOT, "scripts", "neg_control.sh")
    def run(*cmd):
        r = subprocess.run([script, "msg", *cmd], capture_output=True, text=True)
        return r.returncode if "does not build" not in r.stderr else 100
    if run("sh", "-c", 'if [ "$1" = --no-run ]; then exit 1; fi; exit 1', "arg0") != 100:
        raise SystemExit("self-test: neg_control.sh does not report a control that does not build")
    if run("sh", "-c", "exit 0") == 0:
        raise SystemExit("self-test: neg_control.sh accepts a control whose test passes")
    if run("sh", "-c", 'if [ "$1" = --no-run ]; then exit 0; fi; exit 1', "arg0") != 0:
        raise SystemExit("self-test: neg_control.sh refuses a control that builds and fails")
    return 6


def check_ram_literals():
    out = []
    for top in ["kernel/src", "kcore/src", "abi/src", "ksys/src"]:
        for dp, _, fs in os.walk(os.path.join(ROOT, top)):
            for f in fs:
                if not f.endswith(".rs") or f == "selftest.rs" or f.endswith("_tests.rs"):
                    continue
                path = os.path.join(dp, f)
                for n, line in enumerate(open(path), 1):
                    if RAM_LITERAL_RE.search(line.split("//", 1)[0]):
                        out.append(f"PL4: {os.path.relpath(path, ROOT)}:{n} assumes where RAM or the image is (RAM_SIZE, 0x8000_0000, KERNEL_PHYS, ...): it comes from the device tree and the boot code")
    return out


def check_unsafe_inventory():
    """KT14: every `unsafe` in kernel/src is in the audit list with its current hash."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import unsafe_inventory
    return unsafe_inventory.problems()


def check_kernel_allows():
    """KT3 (KERNEL-V1-SPEC 7.4; T279): every allow of a panic-finding lint in the kernel crates carries its `// INVARIANT:` reason."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import kernel_allows
    return ["KT3: " + p for p in kernel_allows.problems()]


def check_stack_allows():
    """KT13 (T289): the large-frame lint in every crate on a kernel stack, and its allows (boot or test only; the frames T289 left in kcore and ksys
    pinned)."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import stack_allows
    return ["KT13: " + p for p in stack_allows.problems()]


WORK_FORM = re.compile(r"^(?:const|capped\([^()]+\)|sliced\([a-z][a-z ]*, \d+\)|blocking\([^()]+\))$")


def work_classes(abi_src, syscalls_md):
    """KW1 (AC6, OD261): every call of `abi::syscall::TABLE` has a work class in SYSCALLS.md's function table (the Work column), and every class is
    made only of the forms `const`, `capped(<limit>)`, `sliced(<unit>, <N>)` and `blocking(<points>)`, joined by ` + `. Returns the problems."""
    body = abi_src[abi_src.index("syscalls! {"):]
    body = body[:body.index("\n    }\n")]
    calls = {n.lower() for n in re.findall(r"^\s+([A-Z][A-Z0-9_]*) = \d+,", body, re.M)}
    head = "| Call | Arguments | Results | Work (KW1) |"
    if head not in syscalls_md:
        return [f"SYSCALLS.md: the function table has no Work column (`{head}`): KW1's work classes (AC6)"]
    at = syscalls_md.index(head)
    rows = syscalls_md[at:syscalls_md.index("\n\n", at)].split("\n")[2:]
    out, classes = [], {}
    for row in rows:
        cells = [c.strip() for c in re.split(r"(?<!\\)\|", row.strip().strip("|"))]
        if len(cells) != 4:
            out.append(f"SYSCALLS.md: a function table row without four cells: {row[:60]!r}")
            continue
        name, work = cells[0], cells[3]
        classes[name] = work
        if not work:
            out.append(f"SYSCALLS.md: `{name}` has no work class (KW1)")
            continue
        for part in work.split(" + "):
            if not WORK_FORM.match(part):
                out.append(f"SYSCALLS.md: `{name}`'s work class `{part}` is not const, capped(<limit>), sliced(<unit>, <N>) or blocking(<points>) (KW1)")
    for c in sorted(calls - classes.keys()):
        out.append(f"SYSCALLS.md: `{c}` (abi::syscall::TABLE) has no row with a work class in the function table (KW1)")
    return out


def check_work_classes():
    return work_classes(read("abi/src/lib.rs"), read("docs/reference/SYSCALLS.md"))


def work_classes_self_test():
    """Planted faults: a call with no class, a call missing from the table, and a class of no known form are refused; the real files pass."""
    abi_src, md = read("abi/src/lib.rs"), read("docs/reference/SYSCALLS.md")
    assert work_classes(abi_src, md) == [], f"the real files: {work_classes(abi_src, md)}"
    row = next(l for l in md.splitlines() if l.startswith("| vmo_decommit |"))
    cells = re.split(r"(?<!\\)\|", row)
    no_class = md.replace(row, "|".join(cells[:-2] + [" ", ""]))
    found = work_classes(abi_src, no_class)
    assert any("`vmo_decommit` has no work class" in f for f in found), f"not refused: a call with no class: {found}"
    missing = md.replace(row + "\n", "")
    found = work_classes(abi_src, missing)
    assert any("`vmo_decommit` (abi::syscall::TABLE) has no row" in f for f in found), f"not refused: a call missing: {found}"
    odd = md.replace(row, "|".join(cells[:-2] + [" bounded(pages) ", ""]))
    found = work_classes(abi_src, odd)
    assert any("`bounded(pages)` is not" in f for f in found), f"not refused: a class of no known form: {found}"
    return 3


NAME_RULE = "**A name is for display only. It is not to be relied on as a kernel or OS mechanism for any other purpose**"


def display_names(abi_src, syscalls_md, invariants_md):
    """OF6 (OD271), the display-name rule: INVARIANTS has the display-name NM1 with the rule's sentence; SYSCALLS.md's `object_set_name` entry and the NAME topic open
    with it; `abi::name::NAME_ARGUMENT` lists only OBJECT_SET_NAME; and no row of the function table but `object_set_name`'s has a `name` argument. Returns the problems."""
    out = []
    if not any(l.startswith("| NM1 (display names") and "A name is for display only" in l for l in invariants_md.splitlines()):
        out.append("INVARIANTS.md: no row NM1 (display names) with the rule `A name is for display only` (OF6)")
    at = syscalls_md.find("### object_set_name(")
    if at < 0:
        out.append("SYSCALLS.md: no `object_set_name` entry (OF6)")
    else:
        body = syscalls_md[at:].split("\n", 2)
        if len(body) < 3 or not body[2].lstrip().startswith(NAME_RULE) or "NM1" not in body[2].split("\n")[0]:
            out.append("SYSCALLS.md: the `object_set_name` entry does not open with the NM1 rule (OF6)")
    if not any(l.startswith("| NAME (6) |") and "label for a person or a tool to read" in l for l in syscalls_md.splitlines()):
        out.append("SYSCALLS.md: the NAME topic row does not lead with the NM1 rule (OF6)")
    m = re.search(r'NAME_ARGUMENT: &\[&str\] = &\[([^\]]*)\]', abi_src)
    if not m or re.findall(r'"([A-Z_]+)"', m.group(1)) != ["OBJECT_SET_NAME"]:
        out.append("abi/src/lib.rs: `abi::name::NAME_ARGUMENT` is not exactly [OBJECT_SET_NAME] (NM1)")
    head = "| Call | Arguments | Results | Work (KW1) |"
    if head in syscalls_md:
        at = syscalls_md.index(head)
        for row in syscalls_md[at:syscalls_md.index("\n\n", at)].split("\n")[2:]:
            cells = [c.strip() for c in re.split(r"(?<!\\)\|", row.strip().strip("|"))]
            if len(cells) == 4 and re.search(r"\bname\b", cells[1], re.I) and cells[0] != "object_set_name":
                out.append(f"SYSCALLS.md: `{cells[0]}` has a name argument; only object_set_name may (NM1)")
    return out


def check_display_names():
    return display_names(read("abi/src/lib.rs"), read("docs/reference/SYSCALLS.md"), read("docs/reference/INVARIANTS.md"))


def display_names_self_test():
    """Plant each fault the display-name check must refuse; returns how many."""
    abi_src, md, inv = read("abi/src/lib.rs"), read("docs/reference/SYSCALLS.md"), read("docs/reference/INVARIANTS.md")
    assert display_names(abi_src, md, inv) == [], f"the real files: {display_names(abi_src, md, inv)}"
    cases = [
        ("no NM1 row", (abi_src, md, inv.replace("| NM1 (display names", "| XX1 (display names"))),
        ("an entry that does not lead with the rule", (abi_src, md.replace("### object_set_name(handle, name, length) -> status\n\n" + NAME_RULE, "### object_set_name(handle, name, length) -> status\n\nGives a name. " + NAME_RULE), inv)),
        ("a second name argument", (abi_src, md.replace("| object_wait | `a0` handle,", "| object_wait | `a0` handle, `a3` a name,"), inv)),
        ("a longer NAME_ARGUMENT", (abi_src.replace('&["OBJECT_SET_NAME"]', '&["OBJECT_SET_NAME", "PROCESS_CREATE"]'), md, inv)),
    ]
    for what, args in cases:
        assert display_names(*args), f"not refused: {what}"
    return len(cases)


def check_syscall_tests():
    """Every error SYSCALLS.md lists for a call has a row in docs/reference/syscall-tests.tsv naming a test that covers it (KT4)."""
    import io, contextlib
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import syscall_tests
    buf = io.StringIO()
    saved = sys.argv
    sys.argv = ["syscall_tests.py", "--quiet"]
    try:
        with contextlib.redirect_stdout(buf):
            syscall_tests.main()
    finally:
        sys.argv = saved
    return [l for l in buf.getvalue().splitlines() if l.strip()]


def check_file_status():
    """T298 (OD206): every status of `proto::file::status` is in docs/reference/FILE-STATUS.md with its number, its libc errno and its
    servers; the check's own self-test plants each fault."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import file_status
    errs = file_status.problems()
    if not errs and file_status.self_test():
        errs.append("scripts/file_status.py --self-test fails")
    return errs


def md_files(paths):
    for p in paths:
        full = os.path.join(ROOT, p)
        if os.path.isfile(full):
            yield p
        for d, dirs, files in os.walk(full):
            dirs[:] = [x for x in dirs if x not in ("target", "third_party", "node_modules")]
            for f in files:
                if f.endswith(".md"):
                    yield os.path.relpath(os.path.join(d, f), ROOT)


def check_layout():
    """Only the work lists and the two entry points live at the root (owner, 2026-11-18)."""
    allowed = {"README.md", "CLAUDE.md"}
    return [f"{f}: documents live under docs/ (specs, reference, records); only {sorted(allowed)} stay at the root"
            for f in os.listdir(ROOT) if f.endswith(".md") and f not in allowed]


# Documents deleted on purpose that the specs (not edited) and work items still name, with what removed them.
REMOVED_DOCS = {"docs/reference/REQUEST-IDS.md": "CALL4, OD421: nothing sends a request again, so no server keeps a table of request ids"}


def check_links():
    """A document named in living text exists: a bare `NAME.md` by its file name anywhere in the tree, a path by its path."""
    names = set()
    for d, dirs, files in os.walk(ROOT):
        dirs[:] = [x for x in dirs if x not in ("target", ".git", "node_modules")]
        names.update(f for f in files if f.endswith(".md"))
    out = []
    for f in md_files(LIVING):
        text = read(f)
        for m in re.finditer(r"(?<![\w/.-])((?:[\w.-]+/)*[A-Za-z0-9_-]+\.md)\b", text):
            ref = m.group(1)
            line = text.count("\n", 0, m.start()) + 1
            base = os.path.basename(ref)
            if base in RETIRED:
                out.append(f"{f}:{line}: names {base}, which is gone; use {RETIRED[base]}")
            elif "/" in ref:
                here = os.path.normpath(os.path.join(os.path.dirname(f), ref))
                if not (os.path.exists(os.path.join(ROOT, ref)) or os.path.exists(os.path.join(ROOT, here))):
                    # a document retired by design (CALL4: the request-id table) may still be named by a spec, which is not edited, and by the work items that built it
                    if ref in REMOVED_DOCS and (f.startswith("docs/specs/") or f.startswith("work/")):
                        continue
                    # a closed work item's file is gone by design (`work.py done`); an old spec amendment may still name it, and a spec is not edited
                    m = re.match(r"^work/([A-Za-z0-9-]+)\.md$", ref)
                    if m and re.search(rf"(?m)^\|[^|]*\|\s*{re.escape(m.group(1))}\s*\|", read("docs/records/done.md")):
                        continue
                    out.append(f"{f}:{line}: {ref} does not exist")
            elif base not in names and not re.match(r"^[a-z]", base):
                out.append(f"{f}:{line}: {ref} does not exist anywhere in the tree")
    return out


def check_specs():
    out = []
    for f in md_files(["docs/specs"]):
        if not re.search(r"^Version: ", read(f), re.M):
            out.append(f"{f}: no `Version:` line under the title")
        for i, line in enumerate(read(f).splitlines(), 1):
            m = PROGRESS.search(line)
            if m:
                out.append(f"{f}:{i}: says {m.group(0)!r}: build progress belongs in work/, not in a spec")
    return out


def check_records_append_only():
    """docs/records/ only grows: against the merge base with origin/main (when there is one), no line may be removed."""
    import subprocess
    try:
        base = subprocess.run(["git", "merge-base", "HEAD", "origin/main"], cwd=ROOT, capture_output=True, text=True,
                              check=True).stdout.strip()
        # (`done.md-e` is no record: a stray backup of `sed -i -e` that was committed by mistake in #905, so that deleting it is allowed)
        diff = subprocess.run(["git", "diff", "--no-renames", "--diff-filter=MD", "-U0", base, "--", "docs/records",
                               ":(exclude)docs/records/done.md-e"],
                              cwd=ROOT, capture_output=True, text=True, check=True).stdout
    except (subprocess.CalledProcessError, FileNotFoundError):
        return []  # no git or no origin/main (a shallow CI checkout): nothing to compare with
    out, cur = [], None
    for line in diff.splitlines():
        if line.startswith("--- a/"):
            cur = line[6:]
        elif line.startswith("-") and not line.startswith("---"):
            out.append(f"{cur}: a line was changed or removed; records are append-only: {line[1:60]!r}")
    return out


NO_RETRY_PATTERN = re.compile(r"\bStatus::Retry\b|\bstatus::RETRY\b|\bSys::Retry\b|\bS::Retry\b")


def no_retry(files):
    """NR9 (OD419): the status RETRY (-16) is deleted and never reused: no Rust source names it (`Status::Retry`, `status::RETRY`). `abi::exception::RETRY` (the exception-resume
    disposition), `proto::retry::RETRY` (a protocol's resend bit) and libc's own `RETRY` flag are other things and do not match. `files` maps a path to its text. Returns the problems."""
    out = []
    for name, text in sorted(files.items()):
        for n, line in enumerate(text.splitlines(), 1):
            if NO_RETRY_PATTERN.search(line):
                out.append(f"{name}:{n}: names the status RETRY, which is deleted (-16 is never reused, OD419, NR9): {line.strip()[:80]}")
    return out


def check_no_retry():
    files = {}
    for top, dirs, names in os.walk(ROOT):
        dirs[:] = [d for d in dirs if d not in ("target", ".git", "node_modules", "third_party")]
        for n in names:
            if n.endswith(".rs"):
                path = os.path.join(top, n)
                with open(path, encoding="utf-8") as f:
                    files[os.path.relpath(path, ROOT)] = f.read()
    return no_retry(files)


def no_retry_self_test():
    """Planted lines: each way of naming the deleted status is refused, and the other things called RETRY pass."""
    for bad in ("Err(Status::Retry)", "x == abi::status::RETRY", "Some(Sys::Retry)"):
        assert no_retry({"a.rs": bad}), f"not refused: {bad}"
    for good in ("abi::exception::RETRY", "proto::retry::RETRY", "static RETRY: AtomicBool", "enum Retry { Now }"):
        assert not no_retry({"a.rs": good}), f"refused: {good}"
    assert check_no_retry() == [], f"the real tree: {check_no_retry()}"
    return 4


# SGN11: the shell waits for events. No nap, no sleep and no wait capped by the clock is in it: the one deadline it makes is the user's own (`wait --timeout`,
# `saturating_add(ms)`); the `sleep` builtin is ish's (`ish/src`), not the shell program's.
SHELL_WAITS = re.compile(r"\b(nap|sleep|sleep_ms|nanosleep)\s*\(|clock_(get|ns)\(\)\s*(\+|\.(saturating|checked|wrapping)_add\((?!ms\)))|\b(port_wait|object_wait)\([^;]*,\s*[0-9]*[1-9][0-9_]*\s*\)")
SHELL_SOURCE = "systools/src/bin/sh.rs"


def shell_waits(text):
    """One problem per line of the shell that names a nap, a sleep or a capped wait (comments aside)."""
    out = []
    for n, line in enumerate(text.splitlines(), 1):
        if SHELL_WAITS.search(line.split("//")[0]):
            out.append(f"{SHELL_SOURCE}:{n}: the shell waits for events (SGN11): no nap, sleep or capped wait: {line.strip()}")
    return out


def check_shell_waits():
    return shell_waits(read(SHELL_SOURCE))


def shell_waits_self_test():
    """Planted lines: each way of capping a wait is refused, and an event's wait passes."""
    bad = ("io::nap(2);", "rt::io::nap(5000);", "sys::sleep(1);", "self.pump(sys::clock_get() + 20);", "let until = deadline.min(sys::clock_get() + 100);",
           "let d = sys::clock_get().saturating_add(2000);", "sys::object_wait(h, signals::TERMINATED, 50);", "sys::port_wait(p, 1_000)")
    for line in bad:
        assert shell_waits(line), f"not refused: {line}"
    good = ("// nap(2) is gone", "sys::object_wait(h, signals::TERMINATED, 0).status", "sys::port_wait(self.port, deadline)", "sys::port_wait(self.port, 0)",
            "let deadline = sys::clock_get().saturating_add(ms);", "if sys::clock_get() >= deadline {", "sys::object_wait(c, signals::PEER_CLOSED, u64::MAX);")
    for line in good:
        assert not shell_waits(line), f"refused: {line}"
    assert check_shell_waits() == [], f"the real tree: {check_shell_waits()}"
    return len(bad) + len(good)


# STR11: the file paths that STR10 made dead are gone and stay gone: the client-held file data of SIO4 (`rt::direct`, its `FileState` page, `op::DATA_VMO`) and the
# append by message (`op::APPEND`: an append is the stream's `APPEND` flag). The reference documents and every source file are scanned; the decision log, the work items and the
# specs (`docs/records`, `work`, `docs/specs`) are history and are not, and this script names the words to look for.
OLD_FILE_PATHS = re.compile(r"\bFileState\b|\bop::APPEND\b|\bop::DATA_VMO\b|\brt::direct\b")
OLD_FILE_PATHS_SKIP = ("target", ".git", "node_modules", "third_party", "records", "specs", "work")
# STR22 (OD445): a pager's VMO is a file, and the kinds that were not are gone: the flags of `pager_create_vmo` that chose them (`vmo_flags::FILE`, `TRAP_DIRTY`), the handle's rights of the plain kind
# (`Rights::PAGER_VMO`) and the kernel's branches and calls that told the kinds apart. Scanned and skipped as the paths above.
OLD_PAGER_KINDS = re.compile(r"\bTRAP_DIRTY\b|\bvmo_flags::FILE\b|\bPAGER_VMO\b|\bis_file_pager\b|\bis_trapped\b|\bset_trap_dirty\b|\bFB_PAGER\b|\bvmos\.file_extent\(|\.trapped\(\)")


# IPK4 (OD443): the system-wide cap on queued bytes is gone: the cap (`ipc_cap`), its three meter functions, the backstop (`ipc_bytes` of `Backstops`, `MAX_IPC_BYTES`) and
# the registry's meter. Scanned and skipped as the paths above (the specs, which keep their dated amendments, and the records are history).
OLD_IPC_CAP = re.compile(r"\bipc_cap\b|\bmeter_try_add\b|\bmeter_take_up_to\b|\bmeter_sub\b|\bMAX_IPC_BYTES\b|\bbackstops\(\)\.ipc_bytes\b|\bBackstops::ipc_bytes\b")


def old_file_paths(files):
    """`files` maps a path to its text. Returns one problem per line that names a deleted file path."""
    out = []
    for name, text in sorted(files.items()):
        for n, line in enumerate(text.splitlines(), 1):
            if OLD_FILE_PATHS.search(line):
                out.append(f"{name}:{n}: names a file path STR11 deleted (FileState, op::APPEND, op::DATA_VMO, rt::direct): {line.strip()[:80]}")
            if OLD_PAGER_KINDS.search(line):
                out.append(f"{name}:{n}: names a kind of pager VMO that STR22 deleted (TRAP_DIRTY, vmo_flags::FILE, PAGER_VMO, is_file_pager, is_trapped, set_trap_dirty, FB_PAGER, Vmos::file_extent, Vmo::trapped): {line.strip()[:80]}")
            if OLD_IPC_CAP.search(line):
                out.append(f"{name}:{n}: names the system-wide cap on queued bytes that IPK4 deleted (ipc_cap, meter_try_add, meter_take_up_to, meter_sub, MAX_IPC_BYTES, Backstops::ipc_bytes): {line.strip()[:80]}")
    return out


def check_old_file_paths():
    files = {}
    for top, dirs, names in os.walk(ROOT):
        dirs[:] = [d for d in dirs if d not in OLD_FILE_PATHS_SKIP]
        for n in names:
            path = os.path.join(top, n)
            rel = os.path.relpath(path, ROOT)
            if rel == os.path.join("scripts", "check_docs.py") or not n.endswith((".rs", ".c", ".h", ".md", ".py", ".tsv", ".txt")):
                continue
            with open(path, encoding="utf-8", errors="replace") as f:
                files[rel] = f.read()
    return old_file_paths(files)


def old_file_paths_self_test():
    """Planted lines: each deleted name is refused, and the names that only look like them pass."""
    for bad in ("use rt::direct::Direct;", "proto::file::FileState::new(0, 0)", "file::op::APPEND", "op::DATA_VMO => {}"):
        assert old_file_paths({"a.rs": bad}), f"not refused: {bad}"
    for good in ("pop::APPEND", "let direct = 1;", "flags::APPEND", "rt::directory", "FileStateless"):
        assert not old_file_paths({"a.rs": good}), f"refused: {good}"
    for bad in ("flags: vmo_flags::FILE | vmo_flags::TRAP_DIRTY", "Rights::PAGER_VMO", "vmos.is_file_pager(id)", "vmos.set_trap_dirty(id)", "x.is_trapped(1)"):
        assert old_file_paths({"a.rs": bad}), f"not refused: {bad}"
    for good in ("vmo_flags::WRITER_PAYS", "Rights::PAGER_FILE", "TRAP_DIRTY_ISNT", "info::file_flags::PAGER", "the dirty trap"):
        assert not old_file_paths({"a.rs": good}), f"refused: {good}"
    for bad in ("let cap = reg.ipc_cap();", "shared.meter_try_add(n)", "reg.meter_take_up_to(a, b)", "x.meter_sub(1)", "abi::limits::MAX_IPC_BYTES", "backstops().ipc_bytes as u64"):
        assert old_file_paths({"a.rs": bad}), f"not refused: {bad}"
    for good in ("the job's ipc_bytes limit", "Limits { ipc_bytes: 1, ..x }", "queued_bytes_scan()", "charged_ipc_bytes", "meter reading"):
        assert not old_file_paths({"a.rs": good}), f"refused: {good}"
    assert check_old_file_paths() == [], f"the real tree: {check_old_file_paths()}"
    return 9


# STR21 (OD445): every place that passes `MAY_WAIT` to `process_map` (a mapping whose touch may stop the caller's thread until another program acts: a File, or a user pager's VMO),
# outside the kernel's own crates and tests, by file, with the number of lines that name it and why. **No server passes it to map, into its own address space, a handle a client
# sent**: a server reads a client's file with a read request or a stream, so `daemons/` names it nowhere. A new use, or a count that is not the listed one, fails the docs check.
MAY_WAIT_USES = {
    "libc/src/compat.rs": (3, "`mmap` of a file maps a File (a copy of it for a private mapping) and `mprotect` to writable maps a private copy of one: the program asked for the file's memory, and a touch that waits for the file's server is its own wait; past the file's end a VMO of a pager already closed is mapped (SGN3), whose touch is a PAGER fault at once and waits for nothing"),
    "libc/src/sigthread.rs": (1, "`__os_silent_pager`, the test hook of the SGN3 acceptance: memory of a pager that never answers, so that a thread of the test waits in its own page fault for ever, which is what the test is about"),
    "libos/src/map.rs": (1, "the dynamic loader maps a program's, its libraries' and `dlopen`'s modules' text and read-only data from their Files into its own process (DL1, DL7): a touch that waits for the file's server is that program's own wait, in the process that asked to run them"),
    "rt/src/spawn.rs": (1, "the loader maps a program's text and read-only data from its File into the new process (DL4): that process's touches wait for the file's server; the spawner never touches the mapping"),
    "init/src/bin/crash.rs": (2, "the suite's test programs: `file_mapper` (a client mapping a File it was handed) and the MM9 pager reader (maps a pager's VMO and touches it to wait for the pager): each is a client that means to wait"),
}
# crates the check does not scan: the ABI's own definition, the kernel's crates (they name the flag to refuse it)
MAY_WAIT_SKIP_DIRS = ("abi", "kcore", "ksys", "kernel", "target", "third_party", ".git", "node_modules")
# the kernel tests' own sources (the suite and the stream tests map Files and pagers' VMOs on purpose, in the process that runs them), and any `tests/` directory
MAY_WAIT_TEST_FILES = ("init/src/bin/suite.rs", "init/src/stream_tests.rs")


def may_wait_scanned(name):
    parts = name.split("/")
    return (name.endswith(".rs") and parts[0] not in MAY_WAIT_SKIP_DIRS and "tests" not in parts[:-1]
            and name not in MAY_WAIT_TEST_FILES)


def may_wait_problems(files):
    """STR21: `files` maps a path to its text. Every scanned file (all `.rs` of the workspace but the skipped crates and the tests) that names `MAY_WAIT` on a line that is not a comment must be in
    `MAY_WAIT_USES` with exactly that many lines; a listed file that names it on another number of lines (or not at all) is a problem too."""
    out = []
    seen = {}
    for name, text in sorted(files.items()):
        if not may_wait_scanned(name):
            continue
        n = sum(1 for line in text.splitlines() if "MAY_WAIT" in line and not line.lstrip().startswith("//"))
        if n:
            seen[name] = n
    for name, n in sorted(seen.items()):
        if name not in MAY_WAIT_USES:
            out.append(f"{name}: names MAY_WAIT on {n} line(s) and is not in scripts/check_docs.py MAY_WAIT_USES with its reason (STR21)")
        elif MAY_WAIT_USES[name][0] != n:
            out.append(f"{name}: names MAY_WAIT on {n} line(s), the list says {MAY_WAIT_USES[name][0]} (STR21): a new use needs its reason on the list")
    for name in MAY_WAIT_USES:
        if name not in seen:
            out.append(f"{name}: listed in MAY_WAIT_USES but passes no MAY_WAIT: take it off the list")
    return out


def check_may_wait():
    files = {}
    for top, dirs, names in os.walk(ROOT):
        dirs[:] = [d for d in dirs if d not in ("target", ".git", "node_modules", "third_party")]
        for n in names:
            if n.endswith(".rs"):
                path = os.path.join(top, n)
                rel = os.path.relpath(path, ROOT).replace(os.sep, "/")
                if may_wait_scanned(rel):
                    with open(path, encoding="utf-8") as f:
                        files[rel] = f.read()
    return may_wait_problems(files)


def may_wait_self_test():
    """Planted uses: a daemon's, an unlisted library's, a new crate's, a wrong count and a stale entry are refused; the listed uses, the kernel's crates, a tests/ directory and the suite pass."""
    one = {"libc/src/compat.rs": "a MAY_WAIT\nb MAY_WAIT\nc MAY_WAIT", "libc/src/sigthread.rs": "MAY_WAIT", "init/src/bin/crash.rs": "MAY_WAIT\nMAY_WAIT", "rt/src/spawn.rs": "MAY_WAIT", "libos/src/map.rs": "MAY_WAIT"}
    assert not may_wait_problems(one), "the listed uses pass"
    assert may_wait_problems({**one, "daemons/src/bin/fsd.rs": "map(abi::map_flags::MAY_WAIT)"}), "a daemon's use is refused"
    assert may_wait_problems({**one, "rt/src/new.rs": "x | MAY_WAIT"}), "an unlisted library use is refused"
    assert may_wait_problems({**one, "newcrate/src/lib.rs": "x | MAY_WAIT"}), "a crate that does not exist yet is scanned"
    assert may_wait_problems({**one, "shell/src/main.rs": "x | MAY_WAIT"}), "a program's use is refused"
    assert may_wait_problems({**one, "libc/src/compat.rs": "a MAY_WAIT\nb MAY_WAIT\nc MAY_WAIT\nd MAY_WAIT"}), "a fourth use in a listed file is refused"
    assert may_wait_problems({"libc/src/compat.rs": "a MAY_WAIT\nb MAY_WAIT\nc MAY_WAIT"}), "a stale entry is refused"
    for ok_name in ("ksys/src/proc.rs", "kcore/src/ipc.rs", "abi/src/lib.rs", "kernel/src/x.rs", "ksys/tests/a.rs", "daemons/tests/a.rs",
                    "init/src/bin/suite.rs", "init/src/stream_tests.rs"):
        assert not may_wait_problems({**one, ok_name: "MAY_WAIT"}), f"{ok_name} is not scanned"
    assert not may_wait_problems({**one, "daemons/src/x.rs": "// MAY_WAIT is not passed here"}), "a comment is not a use"
    assert check_may_wait() == [], f"the real tree: {check_may_wait()}"
    return 12


# Dev-profile optimisation: the OS track is built optimised in the dev profile (root Cargo.toml), crate by crate, and a crate that is added
# without its `[profile.dev.package.<name>]` entry is built at opt-level 0 with nothing to say so; every program that links it is larger and
# slower. So each crate of this repository either has an entry that sets opt-level 2, or is one of those under home/ (opt-level 0 is that
# track's choice) or in this list (only host tools and host tests link them) AND no OS crate links it, directly or through others.
# Third-party crates are not covered: a new one linked into a program needs its entry by hand.
OPT_LEVEL_HOST_ONLY = {"doofs-tools", "failalloc", "netsim"}


def linked_deps(manifest):
    """The package names a manifest links: `[dependencies]` and `[target.*.dependencies]`, not the dev or build ones."""
    out, section = set(), ""
    for line in manifest.splitlines():
        header = re.match(r"\s*\[([^\[\]]+)\]\s*(?:#.*)?$", line)
        if header:
            section = header.group(1)
            table = re.fullmatch(r"(?:target\..+\.)?dependencies\.([\w-]+)", section)
            if table:
                out.add(table.group(1))
        elif re.fullmatch(r"(?:target\..+\.)?dependencies", section):
            dep = re.match(r"([\w-]+)\s*[=.]", line)
            if dep:
                renamed = re.search(r'\bpackage\s*=\s*"([^"]+)"', line)
                out.add(renamed.group(1) if renamed else dep.group(1))
    return out


def opt_level_problems(root_toml, manifests):
    """`manifests`: crate directory -> the text of its Cargo.toml."""
    entries = {}
    for m in re.finditer(r"^\[profile\.dev\.package\.\"?([\w-]+)\"?\][ \t]*(?:#.*)?\n((?:(?!\[).*\n?)*)", root_toml, re.M):
        entries[m.group(1)] = re.search(r"^opt-level\s*=\s*[23][ \t]*(?:#.*)?$", m.group(2), re.M) is not None
    out, crates = [], {}
    for where, text in sorted(manifests.items()):
        name = re.search(r'^\[package\][^\[]*?^name\s*=\s*"([^"]+)"', text, re.M | re.S)
        if name:
            crates[name.group(1)] = (where, linked_deps(text))
        elif re.search(r"^\[package\]", text, re.M):
            out.append(f"{where}/Cargo.toml: no package name found")
    exempt = {n for n, (where, _) in crates.items() if where.startswith("home/") or n in OPT_LEVEL_HOST_ONLY}
    needed = set(crates) - exempt
    todo = list(needed)
    while todo:
        for dep in crates[todo.pop()][1]:
            if dep in crates and dep not in needed:
                needed.add(dep)
                todo.append(dep)
    for name in sorted(needed):
        if not entries.get(name):
            out.append(f"Cargo.toml: the crate {name!r} ({crates[name][0]}/) is the OS track's or linked by it and needs `[profile.dev.package.{name}]` with "
                       "`opt-level = 2` (and `debug = 0` if only programs link it); a crate only host code links goes in OPT_LEVEL_HOST_ONLY (scripts/check_docs.py)")
    return out


def repository_manifests():
    """Every tracked (or staged) Cargo.toml: a path dependency is a workspace member whether or not `members` lists it."""
    import subprocess
    names = subprocess.run(["git", "ls-files", "Cargo.toml", "*/Cargo.toml"], cwd=ROOT, capture_output=True, text=True, check=True).stdout.split()
    return {os.path.dirname(n): read(n) for n in names if os.path.dirname(n)}


def check_opt_levels():
    manifests = repository_manifests()
    if not manifests:
        return ["no Cargo.toml found (scripts/check_docs.py, check_opt_levels)"]
    return opt_level_problems(read("Cargo.toml"), manifests)


def opt_level_self_test():
    crate = lambda n, deps="": f'[package]\nname = "{n}"\nversion = "0.1.0"\n{deps}'
    entry = lambda n, lvl=2: f"[profile.dev.package.{n}]\ndebug = 0\nopt-level = {lvl}\n"
    assert not opt_level_problems(entry("a") + entry("oslibc"), {"a": crate("a"), "libc": crate("oslibc")}), "entries by package name pass"
    assert not opt_level_problems("[profile.dev.package.a] # x\nopt-level = 2 # x\n", {"a": crate("a")}), "trailing comments pass"
    assert not opt_level_problems("", {"home/logo": crate("logo"), "netsim": crate("netsim")}), "home and host-only crates need none"
    assert not opt_level_problems(entry("a"), {"a": crate("a", '[dev-dependencies]\nnetsim = { path = "../netsim" }\n'),
                                               "netsim": crate("netsim")}), "a dev-dependency is not linked"
    uses = lambda dep: f'[dependencies]\n{dep} = {{ path = "../{dep}" }}\n'
    planted = [
        ("no entry", "", {"a": crate("a")}),
        ("an entry for the directory, not the package", entry("libc"), {"libc": crate("oslibc")}),
        ("an entry at opt-level 0", entry("a", 0), {"a": crate("a")}),
        ("an entry without opt-level, before one that has it", "[profile.dev.package.a]\ndebug = 0\n" + entry("b"), {"a": crate("a")}),
        ("only a release entry", "[profile.release.package.a]\nopt-level = 2\n", {"a": crate("a")}),
        ("a home crate an OS crate links", entry("a"), {"a": crate("a", uses("basic")), "home/basic": crate("basic")}),
        ("a home crate linked through another", entry("a") + entry("basic"),
         {"a": crate("a", uses("basic")), "home/basic": crate("basic", uses("console")), "home/console": crate("console")}),
        ("a host-only crate an OS crate links", entry("a"), {"a": crate("a", "[target.'cfg(unix)'.dependencies.netsim]\npath = \"../netsim\"\n"),
                                                             "netsim": crate("netsim")}),
        ("a renamed dependency", entry("a"), {"a": crate("a", '[dependencies]\nx = { package = "netsim", path = "../netsim" }\n'), "netsim": crate("netsim")}),
    ]
    for what, root_toml, manifests in planted:
        assert opt_level_problems(root_toml, manifests), f"{what} is refused"
    assert check_opt_levels() == [], f"the real tree: {check_opt_levels()}"
    return len(planted)


def main():
    problems = []
    for name, phrase, why in STALE:
        if phrase in read(name):
            problems.append(f"{name}: still says {phrase!r} ({why})")

    # Decision log: OD numbers are unique and consecutive.
    log = read("docs/records/decisions.md")
    nums = [int(m.group(1)) for m in re.finditer(r"^\| OD(\d+) \|", log, re.M)]
    seen = set()
    for n in nums:
        if n in seen:
            problems.append(f"decisions.md: OD{n} appears twice")
        seen.add(n)
    if nums:
        missing = [n for n in range(min(nums), max(nums) + 1) if n not in seen]
        if missing:
            problems.append("decisions.md: the decision log has gaps: " + ", ".join(f"OD{n}" for n in missing))

    # The work queue (work/, scripts/work.py): ids, fields, blockers, cycles, the near-term cap.
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import work
    items, errors = work.load()
    problems += errors + work.check(items)

    # Every document the README and CLAUDE.md point at exists.
    for name in ["docs/README.md", "docs/specs/OS-ARCHITECTURE.md", "docs/reference/SYSCALLS.md",
                 "docs/reference/INVARIANTS.md", "docs/records/decisions.md", "docs/records/done.md",
                 "work/README.md"]:
        if not os.path.exists(os.path.join(ROOT, name)):
            problems.append(f"{name} is missing")

    problems += check_layout() + check_links() + check_specs() + check_records_append_only()

    problems += ci_changes_problems(read(".github/workflows/ci.yml")) + ci_changes_allowlist_problems() + alloc_strict_problems(read("Makefile"))
    problems += check_tiers() + check_atomics() + check_nofail() + check_windows() + check_section_takes() + check_syscall_tests() + check_work_classes() + check_display_names() + check_file_status() + check_unsafe_inventory() + check_kernel_allows() + check_stack_allows() + check_arch() + check_workflows() + check_ram_literals() + negative_control_problems(read("Makefile")) + check_boot_kthreads() + check_obj_access() + check_ht_around() + check_no_retry() + check_may_wait() + check_old_file_paths() + check_shell_waits() + check_opt_levels()
    if problems:
        print("docs check FAILED:")
        for p in problems:
            print("  " + p)
        return 1
    print(f"docs check passed ({len(STALE)} stale phrases absent, {len(nums)} decisions, {len(items)} work items)")
    return 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        sys.path.insert(0, os.path.join(ROOT, "scripts"))
        import stack_allows
        stack_allows.self_test()
        planted = work_classes_self_test()
        print(f"no-retry rule self-test passed ({no_retry_self_test()} planted cases)")
        print(f"check_work_classes self-test passed ({planted} planted faults refused)")
        print(f"display_names self-test passed ({display_names_self_test()} planted faults refused)")
        print(f"ci_changes guards self-test passed ({ci_changes_self_test()} planted faults refused)")
        print(f"negative-control rule self-test passed ({negative_control_self_test()} planted faults refused)")
        print(f"boot-thread rule self-test passed ({boot_kthread_self_test()} planted cases)")
        print(f"object-access rule self-test passed ({obj_access_self_test()} planted cases)")
        print(f"old-file-paths rule self-test passed ({old_file_paths_self_test()} planted cases)")
        print(f"MAY_WAIT rule self-test passed ({may_wait_self_test()} planted cases)")
        print(f"shell-waits rule self-test passed ({shell_waits_self_test()} planted cases)")
        print(f"opt-level rule self-test passed ({opt_level_self_test()} planted faults refused)")
        sys.exit(dispatch_self_test())
    sys.exit(main())
