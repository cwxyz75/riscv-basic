#!/usr/bin/env python3
"""What did a pull request touch, and so what must CI run? (SFU1; `changes` in .github/workflows/ci.yml runs this.)

    ci_changes.py             the scan: reads EVENT_NAME and BASE_REF from the environment, runs `git diff` against origin/BASE_REF,
                              and writes os=, home=, smoke= and docs_only= to $GITHUB_OUTPUT (to stdout when that is not set)
    ci_changes.py --self-test the classification on a table of path lists, and the scan of the sources for the Markdown files code reads

A change is **documentation-only** when every path of the diff (both sides of a rename: the diff runs with --no-renames) is a Markdown
file under docs/ or work/, or a top-level or home/ `*.md`, and is not a file that code reads. Anything else (.github/, scripts/, the
Makefile, a *.toml, Cargo.lock, a *.tsv, any source file, any file that is not Markdown) is not. The Markdown files code reads are found
mechanically: every string literal of a tracked source file that names a tracked `*.md` file (a test that reads docs/reference/SYSCALLS.md
is one), so a new reader joins the deny-list without anyone remembering. The docs check's own scripts are not readers: the `docs` job runs
them on every change. A documentation-only change runs only `changes` and `docs` (TESTING.md, "The gates").

The scan **fails closed**: docs_only=true is written only for a successful, non-empty diff of a pull request. An error, an empty list, a
push or a manual dispatch gives docs_only=false (and os, home and smoke true when the diff is not known). If this script itself fails,
the `changes` job fails and every gated job runs (its `if:` tests `needs.changes.result != 'success'`).
"""
import os
import re
import subprocess
import sys

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")

# The scripts that only the docs check runs (the `docs` job runs it on every change). The Markdown files they read do not make a
# change that touches those files need the code tests; every other reader does.
DOCS_CHECK_SCRIPTS = {
    "scripts/check_docs.py", "scripts/ci_changes.py", "scripts/work.py", "scripts/syscall_tests.py", "scripts/file_status.py",
    "scripts/request_ids.py", "scripts/stack_allows.py", "scripts/kernel_allows.py", "scripts/unsafe_inventory.py",
}
SOURCE_SUFFIXES = (".rs", ".py", ".sh", ".c", ".h", ".S", ".mk")  # (not .yml: workflows and actions only name documents in messages)
# The pure crates the OS track shares with the home computer (a change to one is an OS change).
SHARED_HOME = ("home/basic/", "home/console/", "home/basic-script/", "home/turtle/", "home/logo/", "home/rv64/", "home/cartfs/")
LITERAL = re.compile(r'"([^"\\\n]*)"' + "|" + r"'([^'\\\n]*)'")
MD_TOKEN = re.compile(r"[A-Za-z0-9_./-]*[A-Za-z0-9_]\.md\b")


def md_candidate(path):
    """Markdown a documentation-only change may touch: under docs/ or work/, a top-level *.md, or a *.md directly in home/."""
    if not path.endswith(".md"):
        return False
    if path.startswith(("docs/", "work/")):
        return True
    return "/" not in path or (path.startswith("home/") and path.count("/") == 1)


def md_readers(sources, md_files):
    """The tracked Markdown files that some source names in a string literal. `sources` maps path -> text; a line that is only a
    comment or a Python docstring is skipped (a comment names a document without reading it)."""
    found = set()
    for path, text in sources.items():
        if path in DOCS_CHECK_SCRIPTS:
            continue
        in_doc = False  # inside a Python triple-quoted string (a docstring names documents without reading them)
        for line in text.splitlines():
            if path.endswith(".py") and (line.count('"""') + line.count("'''")) % 2 == 1:
                in_doc = not in_doc
                continue
            if path.endswith(".py") and ('"""' in line or "'''" in line):
                continue  # a one-line docstring
            if in_doc or line.lstrip().startswith(("//", "#")) or ".md" not in line:
                continue
            for m in LITERAL.finditer(line):
                for tok in MD_TOKEN.findall(m.group(1) or m.group(2) or ""):
                    name = re.sub(r"^(\./|\.\./|/)+", "", tok)
                    while name.startswith("../"):
                        name = name[3:]
                    for md in md_files:
                        if md == name or md.endswith("/" + name):
                            found.add(md)
    return found


def is_source(path):
    return path.endswith(SOURCE_SUFFIXES) or os.path.basename(path) == "Makefile"


def tracked_files():
    out = subprocess.run(["git", "ls-files"], cwd=ROOT, capture_output=True, text=True, check=True).stdout
    return [p for p in out.splitlines() if p]


def scan_readers():
    files = tracked_files()
    sources = {}
    for p in files:
        if is_source(p):
            try:
                with open(os.path.join(ROOT, p), encoding="utf-8") as f:
                    sources[p] = f.read()
            except (OSError, UnicodeDecodeError):
                pass
    return md_readers(sources, [p for p in files if p.endswith(".md")])


def push_paths(readers):
    """The `paths` filter of ci.yml's push trigger (GitHub applies them in order, the last match wins): everything, less the
    documentation of `md_candidate`, plus the Markdown that code reads."""
    return ["**", "!docs/**/*.md", "!work/**/*.md", "!*.md", "!home/*.md"] + sorted(readers)


def docs_only(paths, readers):
    """True when the (non-empty) list of changed paths is documentation only."""
    return bool(paths) and all(md_candidate(p) and p not in readers for p in paths)


def classify(event, base, diff, readers):
    """The outputs for a run. `diff()` returns the list of changed paths or raises. Fails closed."""
    smoke = event != "pull_request" or base == "main"
    if event != "pull_request":
        return {"os": True, "home": True, "smoke": True, "docs_only": False}
    try:
        paths = diff()
    except Exception:  # noqa: BLE001 - any failure of the scan means "unknown": run everything
        paths = []
    if not paths:
        return {"os": True, "home": True, "smoke": smoke, "docs_only": False}
    os_, home = False, False
    for p in paths:
        if p.endswith(".md"):
            continue
        if p.startswith("home/"):
            home = True
            if p.startswith(SHARED_HOME):
                os_ = True
        else:
            os_ = home = True
    return {"os": os_, "home": home, "smoke": smoke, "docs_only": docs_only(paths, readers)}


def git_diff(base):
    out = subprocess.run(["git", "diff", "--name-only", "--no-renames", f"origin/{base}...HEAD"], cwd=ROOT, capture_output=True,
                         text=True, check=True).stdout
    return [p for p in out.splitlines() if p]


def main():
    event, base = os.environ.get("EVENT_NAME", ""), os.environ.get("BASE_REF", "")
    try:
        readers = scan_readers()
    except Exception:  # noqa: BLE001 - cannot tell what code reads: treat every Markdown file as read (never doc-only)
        readers = None
    if readers is None:
        res = classify(event, base, lambda: [], set())
    else:
        res = classify(event, base, lambda: git_diff(base), readers)
    lines = [f"{k}={'true' if v else 'false'}" for k, v in res.items()]
    print("\n".join(lines))
    out = os.environ.get("GITHUB_OUTPUT")
    if out:
        with open(out, "a", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")
    return 0


def self_test():
    read = {"docs/reference/SYSCALLS.md"}
    table = [
        ("one work file", ["work/T1.md"], True),
        ("a record note", ["docs/records/notes/x.md"], True),
        ("a spec", ["docs/specs/OS-ARCHITECTURE.md"], True),
        ("a prompt", ["docs/prompts/engineer.md"], True),
        ("top-level md", ["CLAUDE.md", "README.md"], True),
        ("home md", ["home/DESIGN.md", "home/BASIC.md"], True),
        ("home md in a subdirectory", ["home/basic/README.md"], False),
        ("a md file a test reads", ["docs/reference/SYSCALLS.md"], False),
        ("that file with other docs", ["work/T1.md", "docs/reference/SYSCALLS.md"], False),
        ("an md and an rs", ["work/T1.md", "kcore/src/lib.rs"], False),
        ("only the workflow", [".github/workflows/ci.yml"], False),
        ("a md under .github", [".github/PULL_REQUEST_TEMPLATE.md"], False),
        ("a script", ["scripts/work.py"], False),
        ("a md under scripts", ["scripts/README.md"], False),
        ("the Makefile", ["Makefile"], False),
        ("a toml", ["kcore/Cargo.toml"], False),
        ("Cargo.lock", ["Cargo.lock"], False),
        ("a tsv under docs", ["docs/reference/syscall-tests.tsv"], False),
        ("a non-Markdown file under docs", ["docs/records/x.txt"], False),
        ("a rename out of docs/ into src (both sides listed)", ["docs/x.md", "kcore/src/x.md"], False),
        ("a rename out of a read file (both sides listed)", ["docs/reference/SYSCALLS.md", "docs/reference/OLD.md"], False),
        ("an empty list (a failed or empty diff)", [], False),
    ]
    bad = []
    for name, paths, want in table:
        got = docs_only(paths, read)
        if got != want:
            bad.append(f"{name}: docs_only({paths}) is {got}, expected {want}")
    # the classification (fails closed)
    def boom():
        raise RuntimeError("git failed")
    cases = [
        ("push", classify("push", "", lambda: ["work/T1.md"], read), {"docs_only": False, "os": True, "home": True, "smoke": True}),
        ("dispatch", classify("workflow_dispatch", "", lambda: ["work/T1.md"], read), {"docs_only": False, "smoke": True}),
        ("failed diff", classify("pull_request", "epic/x", boom, read), {"docs_only": False, "os": True, "home": True, "smoke": False}),
        ("empty diff", classify("pull_request", "main", lambda: [], read), {"docs_only": False, "os": True, "home": True, "smoke": True}),
        ("doc-only into an epic", classify("pull_request", "epic/x", lambda: ["work/T1.md"], read),
         {"docs_only": True, "os": False, "home": False, "smoke": False}),
        ("doc-only into main", classify("pull_request", "main", lambda: ["work/T1.md"], read),
         {"docs_only": True, "os": False, "home": False, "smoke": True}),
        ("the workflow", classify("pull_request", "epic/x", lambda: [".github/workflows/ci.yml"], read),
         {"docs_only": False, "os": True, "home": True}),
        ("a read md alone", classify("pull_request", "epic/x", lambda: ["docs/reference/SYSCALLS.md"], read),
         {"docs_only": False, "os": False, "home": False}),
        ("home only", classify("pull_request", "epic/x", lambda: ["home/kernel/src/main.rs"], read),
         {"docs_only": False, "os": False, "home": True}),
        ("a shared crate", classify("pull_request", "epic/x", lambda: ["home/basic/src/lib.rs"], read),
         {"docs_only": False, "os": True, "home": True}),
    ]
    for name, got, want in cases:
        for k, v in want.items():
            if got[k] != v:
                bad.append(f"{name}: {k} is {got[k]}, expected {v}")
    # the scan of the sources for the documents code reads
    md = ["docs/reference/SYSCALLS.md", "docs/reference/TESTING.md", "work/T1.md", "README.md", "home/basic/README.md"]
    srcs = {
        "kcore/tests/a.rs": 'let s = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/reference/SYSCALLS.md"));\n',
        "kcore/tests/b.rs": '// docs/reference/TESTING.md is only named in a comment\nlet x = 1;\n',
        "scripts/t.py": 'p = os.path.join(ROOT, "work", "T1.md")\nq = open("README.md")\n',
        "scripts/check_docs.py": 'DOC = "docs/reference/TESTING.md"\n',
    }
    got = md_readers(srcs, md)
    # a path built from parts is not found by a string scan, but its last literal ("T1.md") names the file by its basename, which is enough
    want = {"docs/reference/SYSCALLS.md", "README.md", "home/basic/README.md", "work/T1.md"}
    if got != want:
        bad.append(f"md_readers: {sorted(got)}, expected {sorted(want)}")
    real = scan_readers()
    if "docs/reference/SYSCALLS.md" not in real:
        bad.append("the scan of the real sources does not find that kcore/tests/usercopy_status.rs reads docs/reference/SYSCALLS.md")
    if bad:
        print("ci_changes self-test FAILED:")
        for b in bad:
            print("  " + b)
        return 1
    print(f"ci_changes self-test passed ({len(table)} path lists, {len(cases)} scans, the source scan)")
    return 0


if __name__ == "__main__":
    sys.exit(self_test() if sys.argv[1:] == ["--self-test"] else main())
