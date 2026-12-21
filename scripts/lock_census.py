#!/usr/bin/env python3
"""LA2 (OD326 (3), SCHED-SMP-SPEC amendment of 2026-12-07 (g)): the lock allow-list and the two checks that enforce it.

The census (LA1) is what a boot with `census=on` prints: `LOCKCENSUS path=<p> class=<c> takes=<n> refill=<n>` for every non-zero cell, `LOCKCENSUS path=<p>
entries=<n>`, and `LOCKCENSUS end lines=<n>`. The allow-list is `docs/reference/LOCK-ALLOW.md`: two tables this script parses.

    check LOG...       every (class, path) pair with takes > 0 whose class is covered must be in the Allowed table; a census cut off before its `end`
                       line fails; a log with no census lines passes (a boot without `census=on`). A log may hold several boots (CI's census artifacts do).
    check --strict LOG...
                       the epic gate's form (ODL3; the boot harness uses it): also fails a list that has a row labelled `to go:` (the program that removed
                       such takes has ended, so a new one cannot be added), whatever the census shows.
    sites [--list]     counts each covered class's take sites in the source (the regular expression of each entry point, comments excluded) and compares them
                       with the Sites table: equal passes, anything else fails. It also reads the Allowed table as `--strict` does, so a bad list (a
                       `to go:` row, a malformed one) fails the feature gate and not only the next smoke. `--list` prints every site as `class, file:function, entry point`.
    merge LOG...       one table (TSV) of every log's cells summed.
    --self-test        fixtures of census lines and a small fake source tree.

The entry points of the Sites table are written in backticks, and are read by `entry_regex`: a name is a call (`bkl::section` matches `bkl::section(`, a turbofish
allowed; a definition `fn name` is not a call); a text with a parenthesis in it is taken literally; `@suffix` limits it to the files whose path ends with the suffix
(for a name that is common elsewhere: `STATE.lock@riscv64/iommu.rs`). Nothing here runs the kernel.
"""
import contextlib
import io
import os
import re
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ALLOW = os.path.join("docs", "reference", "LOCK-ALLOW.md")
SOURCE_DIRS = ("kernel", "ksys", "klock", "kcore")

# The classes the list covers: every class with one instance or a fixed handful (the census prints the Rust names; case is ignored).
COVERED = ("COLLECTOR", "AIA", "VMOSTORE", "TT", "KSTACK", "IOMMU", "SLOTGROW", "FRAME", "HEAP", "PALLOC", "ENTROPY", "UART", "SLOTLIST")

ALLOWED_BY = re.compile(r"^(?:(?:exception [1234]|OD\d+)(?:, (?:exception [1234]|OD\d+))*|to go: \S.*)$")


# Classes that no longer exist (ODL2: the old global object lock). A census line, an Allowed row or a Sites row that names one is refused.
RETIRED = ("OBJ0",)

# The old lock's module and accessors (ODL2): no source under these directories names them, comments included (`sites` checks it).
GONE_DIRS = ("kernel", "ksys", "kcore")
GONE = re.compile(r"bkl::|with_state|any_state|locked_state")


class Fail(Exception):
    pass


def refuse_retired(cls, where):
    if cls in RETIRED:
        raise Fail(f"{where}: class {cls} was deleted (ODL2): nothing may name it")


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# The census
# ---------------------------------------------------------------------------------------------------------------------------------------------------------

CELL = re.compile(r"^LOCKCENSUS path=(\S+) class=(\S+) takes=(\d+) refill=(\d+)$")
ENTRIES = re.compile(r"^LOCKCENSUS path=(\S+) entries=(\d+)$")
END = re.compile(r"^LOCKCENSUS end lines=(\d+)$")


def parse_log(text, name):
    """The boots in a log: a list of (cells, entries), cells `{(CLASS, path): (takes, refill)}`, entries `{path: n}`. Raises `Fail` for a census that
    was cut off or lost lines. No census line at all: an empty list."""
    boots, cells, entries, count, open_ = [], {}, {}, 0, False
    for raw in text.split("\n"):
        line = raw.strip()
        if not line.startswith("LOCKCENSUS "):
            continue
        open_ = True
        m = END.match(line)
        if m:
            if int(m[1]) != count:
                raise Fail(f"{name}: the census lost or garbled lines: its end line says {m[1]}, {count} came through")
            boots.append((cells, entries))
            cells, entries, count, open_ = {}, {}, 0, False
            continue
        count += 1
        m = CELL.match(line)
        if m:
            refuse_retired(m[2].upper(), f"{name}: {line}")
            key = (m[2].upper(), m[1])
            t, r = cells.get(key, (0, 0))
            cells[key] = (t + int(m[3]), r + int(m[4]))
            continue
        m = ENTRIES.match(line)
        if m:
            entries[m[1]] = entries.get(m[1], 0) + int(m[2])
            continue
        raise Fail(f"{name}: a census line this script does not know: {line}")
    if open_:
        raise Fail(f"{name}: the census was cut off: it has lines and no 'LOCKCENSUS end' (a cut-off census is not a pass)")
    return boots


def read_log(path):
    with open(path, errors="replace") as f:
        return parse_log(f.read(), path)


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# The list
# ---------------------------------------------------------------------------------------------------------------------------------------------------------

def table_rows(text, header):
    """The rows (lists of cells) of the Markdown table whose header row has the cells `header`."""
    rows, state = [], 0
    for line in text.split("\n"):
        s = line.strip()
        if not s.startswith("|"):
            state = 0
            continue
        cells = [c.strip() for c in s.strip("|").split("|")]
        if state == 0:
            if [c.lower() for c in cells] == [h.lower() for h in header]:
                state = 1
            continue
        if state == 1:  # the separator row
            state = 2
            continue
        rows.append(cells)
    return rows


def load_allowed(text):
    """`{(CLASS, path): allowed_by}` from the Allowed table. Raises `Fail` for an empty cell, an unknown class, a malformed `Allowed by` or a duplicate."""
    out = {}
    rows = table_rows(text, ["Class", "Path", "Allowed by"])
    if not rows:
        raise Fail(f"{ALLOW}: no Allowed table (| Class | Path | Allowed by |)")
    for n, r in enumerate(rows, 1):
        if len(r) != 3 or not all(r):
            raise Fail(f"{ALLOW}: Allowed row {n} has an empty cell: {r}")
        cls, path, by = r[0].strip("`").upper(), r[1].strip("`"), r[2].strip("`")
        refuse_retired(cls, f"{ALLOW}: Allowed row {n}")
        if cls not in COVERED:
            raise Fail(f"{ALLOW}: Allowed row {n}: class {cls} is not a covered class")
        if not ALLOWED_BY.match(by):
            raise Fail(f"{ALLOW}: Allowed row {n} ({cls} {path}): 'Allowed by' is '{by}', not 'exception 1|2|3|4', or an OD number")
        if (cls, path) in out:
            raise Fail(f"{ALLOW}: Allowed row {n}: {cls} {path} is listed twice")
        out[(cls, path)] = by
    return out


def load_sites(text):
    """`{CLASS: ([entry points], count)}` from the Sites table."""
    out = {}
    rows = table_rows(text, ["Class", "Entry points", "Sites"])
    if not rows:
        raise Fail(f"{ALLOW}: no Sites table (| Class | Entry points | Sites |)")
    for n, r in enumerate(rows, 1):
        if len(r) != 3 or not all(r):
            raise Fail(f"{ALLOW}: Sites row {n} has an empty cell: {r}")
        cls = r[0].strip("`").upper()
        refuse_retired(cls, f"{ALLOW}: Sites row {n}")
        if cls not in COVERED:
            raise Fail(f"{ALLOW}: Sites row {n}: class {cls} is not a covered class")
        if cls in out:
            raise Fail(f"{ALLOW}: Sites row {n}: {cls} is listed twice")
        eps = re.findall(r"`([^`]+)`", r[1])
        if not eps or not r[2].strip().isdigit():
            raise Fail(f"{ALLOW}: Sites row {n} ({cls}): entry points are backticked names, Sites is a number: {r}")
        out[cls] = (eps, int(r[2].strip()))
    missing = [c for c in COVERED if c not in out]
    if missing:
        raise Fail(f"{ALLOW}: the Sites table has no row for {', '.join(missing)}")
    return out


def refuse_to_go(allowed):
    """`--strict` (ODL3): no row is `to go:`. The lock program that had them has ended (OD326 (7)), so a take is an exception of SCHED-SMP-SPEC (e) or an OD."""
    bad = [f"{cls} `{path}` ({by})" for (cls, path), by in sorted(allowed.items()) if by.startswith("to go:")]
    if bad:
        raise Fail(f"{ALLOW}: a `to go:` row is not allowed (--strict): " + "; ".join(bad))


def read_allow(root):
    with open(os.path.join(root, ALLOW)) as f:
        return f.read()


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# check
# ---------------------------------------------------------------------------------------------------------------------------------------------------------

# The classes the census has that the list does not cover (one instance per object, process, hart, bucket, family; `HOLDNODES`, STR14: one per shard of the hold nodes' table (four a hart), taken alone for the make or retire of one stream or file record: a node's own, never a shared list or a global lock).
PER_INSTANCE = ("HT", "PROC", "PROCS", "THREAD", "PI", "OBJ", "PORTQ", "TIMERQ", "CPUTIMERS", "AS", "FUTEX", "VMO", "RQ", "JOB", "IRQSRC", "IODOM", "HOLDNODES")


def unlisted(boots, allowed):
    """The covered (class, path) pairs with takes > 0 that `allowed` does not name, over the boots of one log: `{(class, path): [takes, entries of the path]}`."""
    bad = {}
    for cells, entries in boots:
        for (cls, path), (takes, _refill) in cells.items():
            if cls not in COVERED and cls not in PER_INSTANCE and takes > 0:
                d = bad.setdefault((cls + " (a class this script does not know: add it to COVERED or PER_INSTANCE)", path), [0, 0])
                d[0] += takes
                d[1] += entries.get(path, 0)
            elif cls in COVERED and takes > 0 and (cls, path) not in allowed:
                d = bad.setdefault((cls, path), [0, 0])
                d[0] += takes
                d[1] += entries.get(path, 0)
    return bad


MAX_SITES = 12


def say_unlisted(bad, root=None, allow_text=None):
    """One short block per offending (class, path): the takes, the sites of the class's entry points (`file:function`, from the Sites table), the row to
    add and the rule. No log noise."""
    try:
        table = load_sites(allow_text if allow_text is not None else read_allow(root or ROOT))
    except (Fail, OSError):
        table = {}
    lines = ["lock_census: FAIL: takes of a covered class on a path the allow-list does not name (docs/reference/LOCK-ALLOW.md):"]
    for (cls, path), (takes, ents) in sorted(bad.items()):
        known = cls in table
        lines.append(f"- class {cls}, path {path}: takes={takes}, entries of the path={ents}")
        if known:
            found = sorted({f"{rel}:{fn}" for rel, _l, fn, _e in find_sites(root or ROOT, table[cls][0])})
            if found:
                shown = found[:MAX_SITES] + ([f"... {len(found) - MAX_SITES} more (`scripts/lock_census.py sites --list`)"] if len(found) > MAX_SITES else [])
                lines.append(f"  sites that take {cls}: " + "; ".join(shown))
            else:
                lines.append(f"  sites that take {cls}: none found in the source (`scripts/lock_census.py sites --list`)")
            lines.append(f"  row to add (only for a take the code already made, with `exception 1` to `exception 4` or an OD number): | {cls} | `{path}` | exception N |")
        else:
            lines.append(f"  {cls} is not known to this script: add it to COVERED (and the Sites table) or PER_INSTANCE")
    lines.append(
        "A new take goes back to the change that made it: take it off this path in this PR (LOCK-ALLOW.md, 'The rules for changing it'; OD326 (3)). "
        "A row is added only for a take the code already made and no run had reached, with the run and the site in the PR (SCHED-SMP-SPEC (g))."
    )
    return lines


def problems(text, name, root=ROOT):
    """For the boot harness: the problems of one boot's census lines (an unlisted covered pair, a bad list), as a list of strings; empty when it is fine."""
    try:
        allow_text = read_allow(root)
        allowed = load_allowed(allow_text)
        refuse_to_go(allowed)
        bad = unlisted(parse_log(text, name), allowed)
    except (Fail, OSError) as e:
        return [f"lock_census: {e}"]
    return say_unlisted(bad, root, allow_text) if bad else []


def check(logs, allow_text, root=ROOT, strict=False):
    allowed = load_allowed(allow_text)
    if strict:
        refuse_to_go(allowed)
    bad, seen_census = {}, False
    for log in logs:
        boots = read_log(log)
        seen_census |= bool(boots)
        if not boots:
            print(f"lock_census check: {log}: no census lines (a boot without census=on): nothing to check")
        for pair, (takes, ents) in unlisted(boots, allowed).items():
            d = bad.setdefault(pair, [0, 0])
            d[0] += takes
            d[1] += ents
    if bad:
        print("\n".join(say_unlisted(bad, root, allow_text)))
        return 1
    if seen_census:
        print(f"lock_census check: ok ({len(logs)} log(s); every take of a covered class is on a listed path)")
    return 0


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# merge
# ---------------------------------------------------------------------------------------------------------------------------------------------------------

def merge(logs):
    cells, entries, boots = {}, {}, 0
    for log in logs:
        for c, e in read_log(log):
            boots += 1
            for k, (t, r) in c.items():
                a, b = cells.get(k, (0, 0))
                cells[k] = (a + t, b + r)
            for p, n in e.items():
                entries[p] = entries.get(p, 0) + n
    print("class\tpath\ttakes\trefill\tentries")
    for (cls, path), (t, r) in sorted(cells.items()):
        print(f"{cls}\t{path}\t{t}\t{r}\t{entries.get(path, 0)}")
    print(f"# {boots} boot(s)", file=sys.stderr)
    return 0


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# sites
# ---------------------------------------------------------------------------------------------------------------------------------------------------------

def entry_regex(ep):
    """(compiled regex, file suffix or None, name) of an entry point's text."""
    name, _, suffix = ep.partition("@")
    name = name.strip()
    pat = re.escape(name) if "(" in name else re.escape(name) + r"\s*(?:::<[^()]*>)?\("
    if re.match(r"\w", name):
        pat = r"(?<![\w.])" + pat  # (not the tail of a longer name, and not a method of the same name: `.jobs()` is an accessor)
    return re.compile(pat), (suffix.strip() or None), name


def strip_comments(text):
    text = re.sub(r"/\*.*?\*/", lambda m: "\n" * m.group(0).count("\n"), text, flags=re.S)
    return "\n".join(re.sub(r"//.*", "", line) for line in text.split("\n"))


def source_files(root, dirs=SOURCE_DIRS):
    for d in dirs:
        for dp, dns, fns in os.walk(os.path.join(root, d)):
            dns[:] = sorted(x for x in dns if x not in ("target", ".git"))
            for fn in sorted(fns):
                if fn.endswith(".rs"):
                    p = os.path.join(dp, fn)
                    yield os.path.relpath(p, root), p


def find_sites(root, eps):
    """Every call site of the entry points `eps`: a list of (file, line, enclosing function, entry point)."""
    rx = [(entry_regex(e), e) for e in eps]
    out, seen = [], set()
    for rel, p in source_files(root):
        with open(p, errors="replace") as f:
            lines = strip_comments(f.read()).split("\n")
        fn = "-"
        for i, line in enumerate(lines, 1):
            m = re.search(r"\bfn\s+(\w+)", line)
            if m:
                fn = m[1]
            for (pat, suffix, name), e in rx:
                if suffix and not rel.endswith(suffix):
                    continue
                for hit in pat.finditer(line):
                    if re.search(r"\bfn\s+" + re.escape(name) + r"\b", line[: hit.end()]):
                        continue  # the definition, not a call
                    if (rel, i, hit.end()) in seen:
                        continue  # two entry points that match the same call (`kmem::jobs` and `jobs` in kmem.rs)
                    seen.add((rel, i, hit.end()))
                    out.append((rel, i, fn, e))
    return out


def find_gone(root):
    """Every line under `GONE_DIRS` that names the deleted lock's module or accessors: a list of `file:line: text`."""
    out = []
    for rel, p in source_files(root, GONE_DIRS):
        with open(p, errors="replace") as f:
            out += [f"{rel}:{i}: {line.strip()}" for i, line in enumerate(f.read().split("\n"), 1) if GONE.search(line)]
    return out


def sites(root, allow_text, listing):
    table = load_sites(allow_text)
    if listing:
        for cls in COVERED:
            for rel, _line, fn, e in sorted(find_sites(root, table[cls][0])):
                print(f"{cls}\t{rel}:{fn}\t{e}")
        return 0
    refuse_to_go(load_allowed(allow_text))  # (ODL3: the list itself, as `--strict` reads it, with no census)
    bad = []
    for cls in COVERED:
        eps, want = table[cls]
        got = len(find_sites(root, eps))
        if got != want:
            bad.append((cls, want, got))
    gone = find_gone(root)
    if gone:
        print("lock_census sites: FAIL: the deleted lock's module or accessors are named (ODL2):")
        for line in gone:
            print("  " + line)
        return 1
    if bad:
        print("lock_census sites: FAIL (docs/reference/LOCK-ALLOW.md, Sites table):")
        for cls, want, got in bad:
            if got > want:
                print(f"  {cls}: {got} take sites, the table says {want}: a new take site is not allowed (OD326 (3)); `scripts/lock_census.py sites --list` names them")
            else:
                print(f"  {cls}: {got} take sites, the table says {want}: lower the number in the table in this PR, so the record of progress moves with the code")
        return 1
    print("lock_census sites: ok (" + ", ".join(f"{c} {table[c][1]}" for c in COVERED) + ")")
    return 0


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# self test
# ---------------------------------------------------------------------------------------------------------------------------------------------------------

ST_ENTRIES = {
    "COLLECTOR": "`PASS.lock@pass.rs`",
    "AIA": "`tbl::section`, `with_tbl`",
    "VMOSTORE": "`STORE.lock@zz.rs`",
    "TT": "`KERNEL.lock@zz.rs`",
    "KSTACK": "`SLOTS.lock`, `slots_lock`",
    "IOMMU": "`STATE.lock@zz.rs`",
    "SLOTGROW": "`self.grow.lock@zz.rs`",
    "FRAME": "`FRAMES.lock@zz.rs`",
    "HEAP": "`HEAPS.lock@zz.rs`",
    "PALLOC": "`PALLOC.lock@zz.rs`",
    "ENTROPY": "`POOL.lock@zz.rs`",
    "UART": "`with_uart@zz.rs`",
    "SLOTLIST": "`self.list.lock@zz.rs`",
}
ST_COUNTS = {"AIA": 4, "COLLECTOR": 1, "KSTACK": 2}  # what the fake tree below has


def st_allow(counts=None):
    c = dict(ST_COUNTS)
    c.update(counts or {})
    return (
        "# fixture\n\n| Class | Path | Allowed by |\n|---|---|---|\n| AIA | `DEBUG_WRITE` | OD326 |\n| KSTACK | `boot` | to go: MLK4 |\n| TT | `idle` | exception 2 |\n\n"
        "| Class | Entry points | Sites |\n|---|---|---|\n" + "".join(f"| {k} | {v} | {c.get(k, 0)} |\n" for k, v in ST_ENTRIES.items())
    )


ST_GOOD = """# boot: x
LOCKCENSUS path=DEBUG_WRITE class=Aia takes=4 refill=0
LOCKCENSUS path=DEBUG_WRITE class=Obj takes=9 refill=0
LOCKCENSUS path=DEBUG_WRITE entries=3
LOCKCENSUS path=boot class=Kstack takes=0 refill=5
LOCKCENSUS path=idle class=Tt takes=2 refill=0
LOCKCENSUS end lines=5
"""


def self_test():
    ok = True

    def expect(name, cond):
        nonlocal ok
        print(("ok   " if cond else "FAIL ") + name)
        ok &= bool(cond)

    def run(fn, *a):
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(io.StringIO()):
            try:
                r = fn(*a)
            except Fail as e:
                r = f"Fail: {e}"
        return r, buf.getvalue()

    with tempfile.TemporaryDirectory() as d:
        def write(rel, text):
            p = os.path.join(d, rel)
            os.makedirs(os.path.dirname(p), exist_ok=True)
            with open(p, "w") as f:
                f.write(text)
            return p

        allow = st_allow()
        clean = lambda text: text.replace("to go: MLK4", "exception 2")  # (the list `sites` accepts: no `to go:` row)
        good = write("good.log", ST_GOOD)
        expect("a listed pair, a refill-only take and an uncovered class pass", run(check, [good], allow)[0] == 0)
        r, out = run(check, [write("unlisted.log", ST_GOOD.replace("DEBUG_WRITE class=Aia", "event_signal class=Aia"))], allow)
        expect("an unlisted covered pair fails and is named with its takes", r == 1 and "AIA" in out and "event_signal" in out and "takes=4" in out)
        extra = ST_GOOD.replace("LOCKCENSUS end", "LOCKCENSUS path=event_signal class=Aia takes=1 refill=0\nLOCKCENSUS end").replace("lines=5", "lines=6")
        r, out = run(check, [write("unlisted2.log", ST_GOOD.replace("DEBUG_WRITE class=Aia", "event_signal class=Aia"))], allow, d)
        expect("a failure names class, path, count, the row to add, the rule and the sites (the fake tree is not written yet: none found)", r == 1 and "class AIA, path event_signal: takes=4" in out and "| AIA | `event_signal` | exception N |" in out and "to go" not in out and "goes back to the change that made it" in out and "OD326 (3)" in out)
        expect("a failure is one block per offending row, with no log noise", out.count("\n- class ") == 1 and "LOCKCENSUS" not in out and "DEBUG_WRITE" not in out)
        expect("one extra Aia line on a good log fails (negative control 2)", run(check, [write("extra.log", extra)], allow)[0] == 1)
        r, _ = run(check, [write("cut.log", ST_GOOD.replace("LOCKCENSUS end lines=5\n", ""))], allow)
        expect("a census with no end line fails", isinstance(r, str) and "cut off" in r)
        expect("an end line that counts wrong fails", isinstance(run(check, [write("short.log", ST_GOOD.replace("lines=5", "lines=9"))], allow)[0], str))
        r, out = run(check, [write("none.log", "boot ok\nPASS\n")], allow)
        expect("a log with no census lines passes and says so", r == 0 and "no census lines" in out)
        two = ST_GOOD + ST_GOOD.replace("DEBUG_WRITE class=Aia", "zz class=Aia")
        expect("a second boot in the same log is checked too", run(check, [write("two.log", two)], allow)[0] == 1)
        expect("an empty Allowed by fails", isinstance(run(check, [good], allow.replace("exception 2", ""))[0], str))
        expect("a malformed Allowed by fails", isinstance(run(check, [good], allow.replace("exception 2", "because"))[0], str))
        expect("an uncovered class in the table fails", isinstance(run(check, [good], allow.replace("| TT |", "| RQ |", 1))[0], str))
        expect("a duplicate row fails", isinstance(run(check, [good], allow.replace("| TT | `idle` | exception 2 |", "| AIA | `DEBUG_WRITE` | OD326 |"))[0], str))

        r, out = run(check, [write("newclass.log", ST_GOOD.replace("class=Obj takes", "class=Brandnew takes"))], allow)
        expect("a class the script does not know fails", r == 1 and "does not know" in out)
        r, out = run(merge, [good, good])
        expect("merge sums takes, refill and entries", r == 0 and "AIA\tDEBUG_WRITE\t8\t0\t6" in out and "KSTACK\tboot\t0\t10\t0" in out)

        # the fake tree: AIA has four sites (one, two twice, c), KSTACK two, COLLECTOR one
        write("kernel/src/a.rs", "fn one() { tbl::section(|| 1); }\nfn two() { crate::tbl::section(|| with_tbl(|s| s)); }\n// tbl::section(|| 3) in a comment\nfn with_tbl() {}\n/* tbl::section(\n) */\n")
        write("klock/src/b.rs", "fn lock_them() { let _ = SLOTS.lock(); slots_lock(false); }\n")
        write("kcore/src/pass.rs", "fn p() { PASS.lock(); }\n")
        write("ksys/src/other.rs", "fn q() { PASS.lock(); }\n")  # the entry names pass.rs alone
        write("kcore/src/target/skipped.rs", "fn z() { tbl::section(|| 0); }\n")
        write("kernel/target/skipped.rs", "fn z() { tbl::section(|| 0); }\n")
        write("kernel/src/c.rs", "fn s(){ tbl::section::<u8>(|| 0); }\n")
        r, out = run(sites, d, clean(st_allow()), False)
        expect("equal counts pass (comments, definitions, target dirs and other files do not count)", r == 0)
        r, _ = run(sites, d, st_allow(), False)
        expect("sites fails a to go row, so the feature gate does", isinstance(r, str) and "to go: MLK4" in r)
        r, out = run(sites, d, clean(st_allow({"AIA": 3})), False)
        expect("a count higher than the table fails and says a new site is not allowed", r == 1 and "AIA: 4 take sites, the table says 3" in out and "new take site" in out)
        r, out = run(sites, d, clean(st_allow({"AIA": 5})), False)
        expect("a count lower than the table fails and says to lower the table", r == 1 and "lower the number" in out)
        r, out = run(check, [write("unlisted3.log", ST_GOOD.replace("DEBUG_WRITE class=Aia", "event_signal class=Aia"))], allow, d)
        expect("a failure lists the file:function sites of the class", "kernel/src/a.rs:one" in out and "kernel/src/a.rs:two" in out and "kernel/src/c.rs:s" in out)
        r, out = run(check, [write("unlisted4.log", ST_GOOD.replace("path=idle class=Tt", "path=zzz class=Kstack").replace("takes=2 refill=0", "takes=7 refill=0"))], allow, d)
        expect("a second class names its own sites and row", r == 1 and "class KSTACK, path zzz: takes=7" in out and "klock/src/b.rs:lock_them" in out and "| KSTACK | `zzz` |" in out)
        r, out = run(sites, d, st_allow(), True)
        expect("--list names file:function", "AIA\tkernel/src/a.rs:one\t" in out and "KSTACK\tklock/src/b.rs:lock_them\t" in out)
        write("kernel/src/c.rs", "fn s(){ tbl::section::<u8>(|| 0); tbl::section(|| 1); }\n")
        r, out = run(sites, d, clean(st_allow()), False)
        expect("a site added fails", r == 1 and "AIA: 5" in out)
        write("kernel/src/c.rs", "fn s(){}\n")
        r, out = run(sites, d, clean(st_allow()), False)
        expect("a site removed fails until the table is lowered", r == 1 and "AIA: 3 take sites" in out)
        expect("a site removed passes once the table is lowered", run(sites, d, clean(st_allow({"AIA": 3})), False)[0] == 0)
        # ODL3: `--strict`, the epic gate's form: a row labelled `to go:` fails, whatever the census shows; an exception row and an OD row pass
        r, out = run(check, [good], allow, d, True)
        expect("strict fails a to go row, naming the class, the path and the label", isinstance(r, str) and "KSTACK" in r and "boot" in r and "to go: MLK4" in r)
        r, out = run(check, [good], allow.replace("to go: MLK4", "exception 2"), d, True)
        expect("strict passes a list of exception and OD rows", r == 0)
        expect("the same to go row passes without strict", run(check, [good], allow, d)[0] == 0)
        r, _ = run(check, [write("none2.log", "boot ok\n")], allow, d, True)
        expect("strict fails a to go row even where the log has no census", isinstance(r, str) and "to go" in r)
        # the harness's own way in (`problems`, on every boot) and the command line's flag
        write(ALLOW, allow)
        r = problems(ST_GOOD, "boot", d)
        expect("the harness's check (problems) is strict: a to go row fails the boot", len(r) == 1 and "a `to go:` row is not allowed" in r[0])
        r, out = run(main, ["lock_census.py", "check", "--strict", good, "--root", d])
        expect("check --strict on the command line fails a to go row", r == 1 and "to go: MLK4" in out)
        expect("check without the flag passes it", run(main, ["lock_census.py", "check", good, "--root", d])[0] == 0)
        write(ALLOW, clean(allow))
        expect("the harness's check passes a list with none", problems(ST_GOOD, "boot", d) == [])

        # ODL2: the deleted class and the deleted lock's names are refused
        r, _ = run(check, [write("obj0.log", ST_GOOD.replace("class=Aia", "class=Obj0"))], allow, d)
        expect("a census line with class OBJ0 fails check", isinstance(r, str) and "OBJ0 was deleted" in r)
        r, _ = run(check, [good], allow.replace("| TT | `idle` | exception 2 |", "| OBJ0 | `idle` | exception 2 |"))
        expect("an Allowed row that names OBJ0 fails", isinstance(r, str) and "OBJ0 was deleted" in r)
        r, _ = run(sites, d, allow + "| OBJ0 | `tbl::section` | 0 |\n", False)
        expect("a Sites row that names OBJ0 fails", isinstance(r, str) and "OBJ0 was deleted" in r)
        for name in ("bkl::lock();", "// see locked_state", "with_state(f);", "any_state();"):
            write("kcore/src/gone.rs", f"fn g() {{}}\n{name}\n")
            r, out = run(sites, d, clean(st_allow()), False)
            expect(f"a source that names a deleted accessor fails sites ({name})", r == 1 and "kcore/src/gone.rs:2" in out)
        write("kcore/src/gone.rs", "fn g() {}\n")

    print("lock_census self-test:", "ok" if ok else "FAILED")
    return 0 if ok else 1


def main(argv):
    root = ROOT
    args = argv[1:]
    if "--root" in args:  # (for experiments on a copy of the tree)
        i = args.index("--root")
        root = args[i + 1]
        del args[i : i + 2]
    if not args:
        print(__doc__)
        return 2
    cmd, rest = args[0], args[1:]
    try:
        if cmd == "--self-test":
            return self_test()
        if cmd == "check":
            strict = "--strict" in rest
            rest = [a for a in rest if a != "--strict"]
            return check(rest, read_allow(root), root, strict) if rest else 2
        if cmd == "merge":
            return merge(rest) if rest else 2
        if cmd == "sites":
            return sites(root, read_allow(root), "--list" in rest)
    except Fail as e:
        print(f"lock_census {cmd}: FAIL: {e}")
        return 1
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
