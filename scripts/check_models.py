#!/usr/bin/env python3
"""The feature gate's compile of the loom and shuttle model tests (`make compile-models`, OD518): `cargo check`, warnings as errors, no test run.

A model file is `#![cfg(any(loom, shuttle))]` (or part of one is), so `compile-tests` compiles it to nothing. What is checked here is derived, not listed:

  * every `<crate>/tests/<name>.rs` with a `cfg` attribute that `loom` or `shuttle` enables is checked under each cfg it names, whether or not a model
    target of the Makefile runs it;
  * the Makefile's model targets are read for what else they build: a test they run under a cfg is checked under it, and extra rustflags of theirs
    (`--cfg shuttle -C debug-assertions=on`) make a variant of their own.

The `fault-*` features of the negative controls are not checked (OD518 has the figures), nor is Miri.

Compiled is not run, so `unrun_problems` (here, `--runs`, and `scripts/check_job_coverage.py`, which the commit hook and CI's `docs` job run) fails
unless every file is also **run** under each cfg it names by a CI job of `ci.yml`: a `cargo test` line of a target the job makes (or of the job's
own), with no `fault-*` feature (a negative control must fail, so it is no passing run) and no choice of test functions (OD519).

`--list` prints what would be checked; `--runs` the run check alone; `--self-test` checks the readers against planted text.
"""
import glob
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CFGS = ("loom", "shuttle")


def predicates(source):
    """The predicate of every `cfg` and `cfg_attr` attribute of `source`, with its strings and its `not(...)`s removed, whatever they nest."""
    source = re.sub(r"(?m)^\s*//.*$", "", source)
    source = re.sub(r'"(?:\\.|[^"\\])*"', '""', source)
    for m in re.finditer(r"#!?\[\s*cfg(?:_attr)?\s*\(", source):
        depth, i = 1, m.end()
        while i < len(source) and depth:
            depth += {"(": 1, ")": -1}.get(source[i], 0)
            i += 1
        pred = source[m.end():i - 1]
        while True:
            n = re.search(r"\bnot\s*\(", pred)
            if not n:
                break
            depth, j = 1, n.end()
            while j < len(pred) and depth:
                depth += {"(": 1, ")": -1}.get(pred[j], 0)
                j += 1
            pred = pred[:n.start()] + pred[j:]
        yield pred


def attribute_cfgs(source):
    """The model cfgs some attribute of `source` is enabled by."""
    return {c for pred in predicates(source) for c in CFGS if re.search(rf"\b{c}\b", pred)}


def unit_model(source):
    """A model test inside a library's source (`#[cfg(all(test, loom))]`), which `--test` does not build."""
    return any(re.search(r"\btest\b", p) and re.search(r"\b(loom|shuttle)\b", p) for p in predicates(source))


def makefile_models(makefile):
    """{(rustflags, package, test)} of every `cargo` line of the Makefile that sets a model cfg in RUSTFLAGS."""
    out = set()
    for line in makefile.replace("\\\n", " ").split("\n"):
        flags = re.search(r'RUSTFLAGS="([^"]*)"', line)
        if not line.startswith("\t") or not re.search(r"--cfg[ =](loom|shuttle)\b", line):
            continue
        if not flags or not re.search(r"--cfg (loom|shuttle)\b", flags.group(1)):
            sys.exit(f"check_models: a model line must set its cfg as `RUSTFLAGS=\"--cfg loom ...\"`: {line.strip()}")
        packages = re.findall(r"\s-p[ =](\S+)", line)
        tests = re.findall(r"\s--test[ =](\S+)", line)
        if len(packages) != 1 or not tests:
            sys.exit(f"check_models: a model line must name one package (`-p`) and its tests (`--test`): {line.strip()}")
        out |= {(flags.group(1), packages[0], t) for t in tests}
    return out


def tree_models():
    """{(cfg, package, test)}: each model file of the tree under each cfg it names."""
    out = set()
    crates = [os.path.dirname(m) for d in ("*", os.path.join("home", "*")) for m in glob.glob(os.path.join(ROOT, d, "Cargo.toml"))]
    for crate in crates:
        for path in glob.glob(os.path.join(crate, "src", "**", "*.rs"), recursive=True):
            if unit_model(open(path).read()):
                sys.exit(f"check_models: {os.path.relpath(path, ROOT)} has a model test in the library's source; put it under tests/")
    # (cargo's two forms of an integration test: `tests/<name>.rs` and `tests/<name>/main.rs`)
    files = [(c, p, os.path.basename(p)[:-3]) for c in crates for p in glob.glob(os.path.join(c, "tests", "*.rs"))]
    files += [(c, p, os.path.basename(os.path.dirname(p))) for c in crates for p in glob.glob(os.path.join(c, "tests", "*", "main.rs"))]
    for crate, path, name in files:
        cfgs = attribute_cfgs(open(path).read())
        if cfgs:
            manifest = open(os.path.join(crate, "Cargo.toml")).read()
            package = re.search(r'^name\s*=\s*"([^"]+)"', manifest, re.M).group(1)
            out |= {(c, package, name) for c in cfgs}
    return out


def recipes(makefile):
    """{target: (prerequisites, recipe lines)}."""
    out = {}
    for m in re.finditer(r"^([\w.%-]+):(?![=])([^\n=]*)\n((?:\t[^\n]*\n|#[^\n]*\n)*)", makefile.replace("\\\n", " "), re.M):
        pre, lines = out.get(m.group(1), ([], []))
        out[m.group(1)] = (pre + m.group(2).split("#")[0].split(), lines + [x[1:] for x in m.group(3).split("\n") if x.startswith("\t")])
    return out


def command(line):
    """`line` of a recipe or of ci.yml as a command that runs and can fail its job: None for a comment, an `echo`, a forgiven line (`-`, `||`)."""
    line = line.strip().lstrip("@")
    return None if line.startswith(("#", "echo", "-")) and not line.startswith("- ") or "||" in line else line


def made(arguments):
    """The targets of a `make` call's arguments; none if it has an option or a variable (`-n` runs nothing, and a variable may change what runs)."""
    words = arguments.split()
    return [] if any(w.startswith("-") or "=" in w for w in words) else words


def ci_commands(ci, makefile):
    """The command lines CI runs: ci.yml's own, and the recipes of every target it makes, with their prerequisites and `$(MAKE)` calls."""
    rules = recipes(makefile)
    lines = [c for c in map(command, ci.replace("\\\n", " ").split("\n")) if c is not None]
    todo = [t for x in lines for m in re.findall(r"(?:^(?:- )?(?:run:\s*)?|&&\s*)make ([^#&;]+)", x) for t in made(m)]
    done = set()
    while todo:
        target = todo.pop()
        if target in done or target not in rules:
            continue
        done.add(target)
        pre, recipe = rules[target]
        recipe = [c for c in map(command, recipe) if c is not None]
        todo += pre + [t for x in recipe for m in re.findall(r"\$\(MAKE\) ([^#&;]+)", x) for t in made(m)]
        lines += recipe
    return lines


def whole_runs(lines):
    """{(cfg, package, test)} that `lines` run to pass, every function of it. An allow-list: a line with any argument but these four of cargo's (a test-name
    filter, `--features` in any spelling, `--no-run`) or any but these two of the test binary's (`--skip`, `--ignored`) is not counted."""
    out = set()
    for line in lines:
        line = command(line)
        flags = line and re.search(r'RUSTFLAGS="([^"]*)"', line)
        if not flags:
            continue
        m = re.fullmatch(r'(?:- )?(?:run:\s*)?RUSTFLAGS="[^"]*"\s+cargo test((?:\s+(?:--release|(?:-p|--test|--target-dir)[ =][\w./-]+))+)'
                         r'(?:\s+--(?:\s+--(?:nocapture|test-threads=\d+))*)?', line)
        if not m:
            continue
        for c in re.findall(r"--cfg (loom|shuttle)\b", flags.group(1)):
            for package in re.findall(r"\s-p[ =](\S+)", m.group(1)):
                out |= {(c, package, t) for t in re.findall(r"\s--test[ =](\S+)", m.group(1))}
    return out


def unrun_problems(ci=None, makefile=None):
    ci = ci if ci is not None else open(os.path.join(ROOT, ".github/workflows/ci.yml")).read()
    makefile = makefile if makefile is not None else open(os.path.join(ROOT, "Makefile")).read()
    unrun = tree_models() - whole_runs(ci_commands(ci, makefile))
    return [f"{package}/tests/{test}.rs names `{c}` and no CI job runs it whole under {c} (a model that is compiled and never run proves nothing)"
            for c, package, test in sorted(unrun)]


def wanted():
    """{rustflags: {package: set of tests}}."""
    runs = makefile_models(open(os.path.join(ROOT, "Makefile")).read())
    runs |= {(f"--cfg {c}", package, name) for c, package, name in tree_models()}
    out = {}
    for flags, package, test in runs:
        out.setdefault(flags, {}).setdefault(package, set()).add(test)
    return out


def self_test():
    assert attribute_cfgs("#![cfg(any(loom, shuttle))]\n") == {"loom", "shuttle"}
    assert attribute_cfgs("#[cfg(not(any(loom, shuttle)))]\n") == set()
    assert attribute_cfgs("#[cfg(all(loom, not(miri)))]\nfn f() {}\n") == {"loom"}
    assert attribute_cfgs("// #![cfg(loom)]\n") == set()
    line = '\t@RUSTFLAGS="--cfg shuttle -C debug-assertions=on" cargo test -p kcore --release --test a --test b\n'
    assert makefile_models(line) == {("--cfg shuttle -C debug-assertions=on", "kcore", t) for t in ("a", "b")}
    assert makefile_models("\tcargo test -p kcore --test a\n") == set()
    assert attribute_cfgs('#[cfg_attr(miri, ignore = "shuttle\'s stacks")]\n') == set()
    assert unit_model("#[cfg(all(test, loom))]\nmod t {}\n") and not unit_model("#[cfg(all(test, not(any(loom, shuttle))))]\n")
    ci = "jobs:\n  m:\n    steps:\n      - run: make a\n"
    mk = 'a: b\n\t@$(MAKE) c\nb:\n\tRUSTFLAGS="--cfg loom" cargo test -p k --release --test x\nc:\n\tRUSTFLAGS="--cfg shuttle" cargo test -p k --test x --test y\n'
    assert whole_runs(ci_commands(ci, mk)) == {("loom", "k", "x"), ("shuttle", "k", "x"), ("shuttle", "k", "y")}
    # (none of these is a run: nobody makes the target, a negative control, a choice of functions, a commented-out line)
    assert whole_runs(ci_commands(ci.replace("make a", "make z"), mk)) == set()
    for bad in ('--features fault-z --test x', '--features "a fault-z" --test x', '-F fault-z --test x', '--all-features --test x', '--test x one_function',
                'one_function --test x', '--test x -- --exact one', '--test x -- --ignored', '--test x -- --skip two', '--test x --no-run', '--test x || true'):
        assert whole_runs([f'\tRUSTFLAGS="--cfg loom" cargo test -p k {bad}']) == set(), bad
    for prefix in ("# ", "-", "@echo "):
        assert whole_runs([f'\t{prefix}RUSTFLAGS="--cfg loom" cargo test -p k --test x']) == set(), prefix
    # (a sub-make or a `make` line that is commented out, only printed, forgiven or a dry run makes nothing)
    for sub in ("# $(MAKE) c", '@echo "run $(MAKE) c by hand"', "-$(MAKE) c", "$(MAKE) c || true", "$(MAKE) -n c"):
        assert not {r for r in whole_runs(ci_commands(ci, mk.replace("@$(MAKE) c", sub))) if r[0] == "shuttle"}, sub
    for call in ("make a || true", "make -n a", "# make a"):
        assert whole_runs(ci_commands(ci.replace("make a", call), mk)) == set(), call
    # the tree: no model is unrun, and each is missed once its runs are gone
    assert not unrun_problems(), unrun_problems()
    real_ci = open(os.path.join(ROOT, ".github/workflows/ci.yml")).read()
    real_mk = open(os.path.join(ROOT, "Makefile")).read()
    assert unrun_problems(real_ci, real_mk.replace("--test observer_concurrency", "--test gone"))
    assert unrun_problems(real_ci.replace("run: make os-models-loom-observers\n", "run: true\n"), real_mk)
    try:
        makefile_models("\texport RUSTFLAGS='--cfg loom'; cargo test -p kcore --test a\n")
        raise AssertionError("a model line of another form was not refused")
    except SystemExit:
        pass
    got = wanted()
    # (the break that showed the need: this file must be checked under both)
    for c in CFGS:
        assert "observer_concurrency" in got[f"--cfg {c}"]["kcore"]
    # every crate that depends on a checker for a cfg has something checked under it
    for d in ("*", os.path.join("home", "*")):
        for manifest in glob.glob(os.path.join(ROOT, d, "Cargo.toml")):
            text = open(manifest).read()
            package = re.search(r'^name\s*=\s*"([^"]+)"', text, re.M)
            for c in re.findall(r"^\[target\.'cfg\((loom|shuttle)\)'", text, re.M):
                assert package.group(1) in got.get(f"--cfg {c}", {}), f"nothing of {package.group(1)} is checked under {c}"


def main():
    if "--self-test" in sys.argv:
        self_test()
        return 0
    failed = unrun_problems()
    for problem in failed:
        print(f"check_models: {problem}", file=sys.stderr)
    if "--runs" in sys.argv:
        return 1 if failed else 0
    failed = ["a model that is never run"] if failed else []
    checks = wanted()
    if any(f"--cfg {c}" not in checks for c in CFGS):
        sys.exit("check_models: found no model test under one of loom and shuttle")
    for flags, packages in sorted(checks.items()):
        # (a target directory per rustflags: they would rebuild each other's crates)
        target = os.path.join("target", "check-models" + re.sub(r"[^a-z]+", "-", flags))
        for package, tests in sorted(packages.items()):
            if "--list" in sys.argv:
                print(flags, "|", package, "|", " ".join(sorted(tests)))
                continue
            cmd = ["cargo", "check", "-p", package, "--release", "--target-dir", target]
            cmd += [a for t in sorted(tests) for a in ("--test", t)]
            print(f"RUSTFLAGS=\"{flags} -Dwarnings\" {' '.join(cmd)}", flush=True)
            if subprocess.run(cmd, cwd=ROOT, env=dict(os.environ, RUSTFLAGS=f"{flags} -Dwarnings")).returncode:
                failed.append(f"{package} ({flags})")
    if failed:
        print("check_models FAILED: " + ", ".join(failed), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
