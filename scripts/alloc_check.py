#!/usr/bin/env python3
"""FA2 (OD422, FA0): the dependency check that keeps the daemons free of `alloc`. No network and no build: it reads manifests and `Cargo.lock`.

The owner's rule is that a daemon refuses with NO_MEMORY and keeps running. Rust's ordinary collections cannot report a refused allocation, so the rule is
kept by structure: only the `falloc` crate declares `extern crate alloc`, and everything a daemon links is either alloc-free or on a list that only shrinks.
This script computes what the `daemons` package links and holds it to `docs/reference/ALLOC-ALLOW.md`:

  * the closure of `daemons/Cargo.toml` over normal dependencies (resolved features included; dev-dependencies, build-dependencies and `cfg(loom)` or
    `cfg(shuttle)` dependencies are not part of what the user target links);
  * every workspace crate in the closure: no file of its `src/` may contain `extern crate alloc`, `::alloc::` or `alloc::`, unless the crate is `falloc` or is
    on the not-yet list; a crate on the list that no longer links alloc (or left the closure) must come off it;
  * every daemon (each `daemons/src/bin/*.rs` and the modules it includes with `#[path]`): the same, with the not-yet list's `daemon` rows;
  * every third-party crate in the closure (from `Cargo.lock`): it must be on the whitelist, at the version its line says;
  * `into_box`, `from_box` and `try_to_vec` (falloc's calls whose types are `alloc`'s, which need no import to use) in a daemon or an alloc-free crate;
  * `or_abort` (the named startup helper): each daemon's count is printed, and may not rise above the table's.

    alloc_check.py              check the tree (the commit hook and the feature gate run this)
    alloc_check.py --report     also print the closure and every daemon's state
    alloc_check.py --self-test  plant each fault in a temporary tree and check that each fails (`make docs-check` runs this)

`Cargo.toml` is read with `tomllib` (Python 3.11 and later); older Pythons use the small reader below, which the self-test checks against `tomllib` where both exist.
"""
import contextlib
import os
import re
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ALLOW = os.path.join("docs", "reference", "ALLOC-ALLOW.md")
PACKAGE = "daemons"  # the package whose closure is checked
EXEMPT = "falloc"  # the one crate that may declare `extern crate alloc`
SKIP_CFG = re.compile(r"^cfg\(\s*(?:(?:loom|shuttle)|any\(\s*(?:loom|shuttle)(?:\s*,\s*(?:loom|shuttle))*\s*,?\s*\))\s*\)$")
SKIP_TARGETS = ("loom", "shuttle")  # a `[target.'cfg(...)'.dependencies]` table that names one of these is not linked into the user target

# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# TOML: tomllib when there is one, else the subset Cargo manifests and Cargo.lock use (tables, arrays of tables, dotted keys, strings, booleans, numbers,
# arrays, inline tables, comments).


def _strip_comment(line):
    out, i, q = [], 0, None
    while i < len(line):
        c = line[i]
        if q:
            out.append(c)
            if q == '"' and c == "\\" and i + 1 < len(line):
                out.append(line[i + 1])
                i += 1
            elif c == q:
                q = None
        elif c in "\"'":
            q = c
            out.append(c)
        elif c == "#":
            break
        else:
            out.append(c)
        i += 1
    return "".join(out).rstrip()


def _depth(s):
    d, q, i = 0, None, 0
    while i < len(s):
        c = s[i]
        if q:
            if q == '"' and c == "\\":
                i += 1
            elif c == q:
                q = None
        elif c in "\"'":
            q = c
        elif c in "[{":
            d += 1
        elif c in "]}":
            d -= 1
        i += 1
    return d


def _ws(s, i):
    while i < len(s) and s[i] in " \t\r\n":
        i += 1
    return i


def _key(s, i):
    parts = []
    while True:
        i = _ws(s, i)
        if s[i] in "\"'":
            v, i = _string(s, i)
        else:
            j = i
            while j < len(s) and (s[j].isalnum() or s[j] in "_-"):
                j += 1
            if j == i:
                raise ValueError("bad key in %r" % s)
            v, i = s[i:j], j
        parts.append(v)
        i = _ws(s, i)
        if i < len(s) and s[i] == ".":
            i += 1
            continue
        return parts, i


_ESC = {"b": "\b", "t": "\t", "n": "\n", "f": "\f", "r": "\r", '"': '"', "\\": "\\"}


def _string(s, i):
    q = s[i]
    if s.startswith(q * 3, i):
        raise ValueError("multi-line strings are not supported by the small TOML reader")
    i += 1
    out = []
    if q == "'":
        j = s.index("'", i)
        return s[i:j], j + 1
    while s[i] != '"':
        if s[i] == "\\":
            e = s[i + 1]
            if e in _ESC:
                out.append(_ESC[e])
                i += 2
            elif e in "uU":
                n = 4 if e == "u" else 8
                out.append(chr(int(s[i + 2 : i + 2 + n], 16)))
                i += 2 + n
            else:
                raise ValueError("bad escape")
        else:
            out.append(s[i])
            i += 1
    return "".join(out), i + 1


def _value(s, i):
    i = _ws(s, i)
    c = s[i]
    if c in "\"'":
        return _string(s, i)
    if c == "[":
        arr, i = [], i + 1
        while True:
            i = _ws(s, i)
            if s[i] == "]":
                return arr, i + 1
            v, i = _value(s, i)
            arr.append(v)
            i = _ws(s, i)
            if s[i] == ",":
                i += 1
    if c == "{":
        tab, i = {}, i + 1
        while True:
            i = _ws(s, i)
            if s[i] == "}":
                return tab, i + 1
            k, i = _key(s, i)
            i = _ws(s, i)
            assert s[i] == "="
            v, i = _value(s, i + 1)
            _put(tab, k, v)
            i = _ws(s, i)
            if s[i] == ",":
                i += 1
    j = i
    while j < len(s) and s[j] not in ",]} \t\r\n":
        j += 1
    tok = s[i:j]
    if tok in ("true", "false"):
        return tok == "true", j
    try:
        return int(tok.replace("_", ""), 0), j
    except ValueError:
        return float(tok), j


def _put(tab, keys, v):
    for k in keys[:-1]:
        tab = tab.setdefault(k, {})
        if isinstance(tab, list):
            tab = tab[-1]
    tab[keys[-1]] = v


def mini_toml(text):
    root, cur = {}, None
    cur = root
    lines = text.splitlines()
    n = 0
    while n < len(lines):
        line = _strip_comment(lines[n])
        n += 1
        if not line.strip():
            continue
        if line.lstrip().startswith("["):
            arr = line.lstrip().startswith("[[")
            body = line.strip()[2:-2] if arr else line.strip()[1:-1]
            keys, _ = _key(body, 0)
            t = root
            for k in keys[:-1]:
                t = t.setdefault(k, {})
                if isinstance(t, list):
                    t = t[-1]
            if arr:
                t.setdefault(keys[-1], []).append({})
                cur = t[keys[-1]][-1]
            else:
                cur = t.setdefault(keys[-1], {})
            continue
        while _depth(line) > 0 and n < len(lines):  # an array or inline table that goes on over the next lines
            line += " " + _strip_comment(lines[n])
            n += 1
        k, i = _key(line, 0)
        i = _ws(line, i)
        assert line[i] == "=", line
        v, _ = _value(line, i + 1)
        _put(cur, k, v)
    return root


def parse_toml(text):
    try:
        import tomllib
    except ImportError:
        return mini_toml(text)
    return tomllib.loads(text)


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# Rust source: comments and string literals out, so that prose and messages never count.


def strip_rust(src, strings=True):
    out, i, n = [], 0, len(src)
    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
        elif src.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif src.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    out.append("\n" if src[i] == "\n" else "")
                    i += 1
        elif c == "r" and re.match(r'r#*"', src[i : i + 40]) and not (i and (src[i - 1].isalnum() or src[i - 1] == "_") and src[i - 1] != "b"):
            h = len(re.match(r"r(#*)", src[i:]).group(1))
            end = src.find('"' + "#" * h, i + 2 + h)
            end = n if end < 0 else end + 1 + h
            out.append("\n" * src.count("\n", i, end) if strings else src[i:end])
            i = end
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            out.append("\n" * src.count("\n", i, j) if strings else src[i : j + 1])
            i = j + 1
        elif c == "'":
            m = re.match(r"'(?:\\[^']*|[^\\'])'", src[i : i + 14])
            if m:  # a character literal; otherwise a lifetime
                out.append("" if strings else m.group(0))
                i += m.end()
            else:
                out.append(c)
                i += 1
        else:
            out.append(c)
            i += 1
    return "".join(out)


# `alloc::` as a path's first segment (`core::alloc::Layout` and `falloc::` are not it), `::alloc::`, and the declaration.
ALLOC_RE = re.compile(r"\bextern\s+crate\s+alloc\b|(?<![A-Za-z0-9_:])alloc::|(?<![A-Za-z0-9_])::alloc::")
# falloc's calls whose types are `alloc`'s (FA1): a daemon that names one needs no `alloc` import to hold a `Box` or a `Vec` that allocates infallibly later.
HATCH_RE = re.compile(r"\b(?:into_box|from_box|try_to_vec)\b")
ABORT_RE = re.compile(r"\bor_abort\b")
PATH_RE = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]')


def rust_files(d):
    for dp, dn, fn in os.walk(d):
        dn.sort()
        for f in sorted(fn):
            if f.endswith(".rs"):
                yield os.path.join(dp, f)


def read(p):
    with open(p, encoding="utf-8") as f:
        return f.read()


def scan(files):
    """(the files that link alloc, the files that use a hatch, the number of `or_abort` words) of these Rust files."""
    alloc, hatch, aborts = [], [], 0
    for p in files:
        s = strip_rust(read(p))
        if ALLOC_RE.search(s):
            alloc.append(p)
        if HATCH_RE.search(s):
            hatch.append(p)
        aborts += len(ABORT_RE.findall(s))
    return alloc, hatch, aborts


def module_files(top):
    """A daemon's own file and every module it includes with `#[path]` (and they, in turn)."""
    seen, todo = [], [top]
    while todo:
        p = todo.pop()
        if p in seen or not os.path.exists(p):
            continue
        seen.append(p)
        for m in PATH_RE.finditer(strip_rust(read(p), strings=False)):
            todo.append(os.path.normpath(os.path.join(os.path.dirname(p), m.group(1))))
    return seen


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# The workspace and the closure.


class Refuse(Exception):
    """A manifest the check cannot read safely: refused, not guessed."""


class Workspace:
    def __init__(self, root):
        self.root = root
        top = parse_toml(read(os.path.join(root, "Cargo.toml")))
        self.crates = {}
        for m in top.get("workspace", {}).get("members", []):
            mp = os.path.join(root, m, "Cargo.toml")
            if os.path.exists(mp):
                man = parse_toml(read(mp))
                self.crates[man["package"]["name"]] = {"dir": os.path.join(root, m), "man": man}
        lock = parse_toml(read(os.path.join(root, "Cargo.lock")))
        self.lock = lock.get("package", [])

    def deps(self, name):
        """The normal dependencies of a crate: (package name, dependency table), the cfg(loom) and cfg(shuttle) tables left out."""
        man = self.crates[name]["man"]
        out = list(man.get("dependencies", {}).items())
        for cfg, tab in man.get("target", {}).items():
            if SKIP_CFG.match(cfg):
                continue
            if any(w in cfg for w in SKIP_TARGETS):
                raise Refuse("alloc_check: %s: the target table `%s` names loom or shuttle in a form the check does not skip (only `cfg(loom)`, `cfg(shuttle)` and `cfg(any(...))` of them): write it so" % (name, cfg))
            out += list(tab.get("dependencies", {}).items())
        res = []
        for key, d in out:
            d = {"version": d} if isinstance(d, str) else d
            if d.get("workspace"):
                raise Refuse("alloc_check: %s: `workspace = true` dependency %s is not supported" % (name, key))
            pkg = d.get("package", key)
            if "path" in d and pkg not in self.crates:
                raise Refuse("alloc_check: %s: the path dependency `%s` is not a workspace member, so the check cannot read it" % (name, key))
            res.append((pkg, key, d))
        return res

    def closure(self, top):
        """Workspace crates reachable from `top` with their features resolved, and the third-party package names they ask for."""
        want = {top: (set(), True)}  # crate -> (features asked for, default features on)
        third, enabled = set(), {}
        self.sigs = {}
        changed = True
        while changed:
            changed = False
            third = set()
            for name in list(want):
                feats, default = want[name]
                table = self.crates[name]["man"].get("features", {})
                deps = self.deps(name)
                optional = {k for _, k, d in deps if d.get("optional")}
                explicit = {e[4:] for fl in table.values() for e in fl if e.startswith("dep:")}
                on = set(feats) | ({"default"} if default and "default" in table else set())
                dep_on, dep_feats, weak = set(), {}, []
                stack = list(on)
                seen = set()
                while stack:
                    f = stack.pop()
                    if f in seen:
                        continue
                    seen.add(f)
                    if f in optional and f not in explicit:
                        dep_on.add(f)  # the implicit feature of an optional dependency
                    for e in table.get(f, []):
                        if e.startswith("dep:"):
                            dep_on.add(e[4:])
                        elif "/" in e:
                            d, ft = e.split("/", 1)
                            if d.endswith("?"):
                                weak.append((d[:-1], ft))
                            else:
                                dep_on.add(d)
                                dep_feats.setdefault(d, set()).add(ft)
                        else:
                            stack.append(e)
                for d, ft in weak:
                    if d in dep_on or d not in optional:
                        dep_feats.setdefault(d, set()).add(ft)
                enabled[name] = seen
                for pkg, key, d in deps:
                    if d.get("optional") and key not in dep_on:
                        continue
                    if pkg in self.crates:
                        f = set(d.get("features", [])) | dep_feats.get(key, set())
                        df = d.get("default-features", True)
                        old = want.get(pkg)
                        new = (f | (old[0] if old else set()), df or (old[1] if old else False))
                        if old != new:
                            want[pkg] = new
                            changed = True
                    else:
                        third.add(pkg)
                        sig = "default-features=%s features=%s" % ("on" if d.get("default-features", True) else "off", ",".join(sorted(d.get("features", []))) or "none")
                        self.sigs.setdefault(pkg, set()).add(sig)
        return want, third

    def third_party(self, names):
        """Package (name, version) of the lock reachable from these third-party names."""
        by_name = {}
        for p in self.lock:
            if "source" in p:
                by_name.setdefault(p["name"], []).append(p)
        out, todo = {}, [p for n in sorted(names) for p in by_name.get(n, [])]
        while todo:
            p = todo.pop()
            k = (p["name"], p["version"])
            if k in out:
                continue
            out[k] = p
            for d in p.get("dependencies", []):
                parts = d.split()
                for q in by_name.get(parts[0], []):
                    if len(parts) < 2 or q["version"] == parts[1]:
                        todo.append(q)
        return out


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# ALLOC-ALLOW.md


def parse_allow(root):
    """(whitelist {name: (version, why)}, not-yet crates {name: why}, not-yet daemons {name: why}, or_abort {daemon: count}, problems)."""
    p = os.path.join(root, ALLOW)
    if not os.path.exists(p):
        return {}, {}, {}, {}, ["%s is missing" % ALLOW]
    white, crates, daemons, aborts, bad = {}, {}, {}, {}, []
    section = None
    for n, line in enumerate(read(p).splitlines(), 1):
        if line.startswith("## "):
            h = line[3:].lower()
            section = "white" if "whitelist" in h else "notyet" if "not yet" in h else "abort" if "or_abort" in h else None
            continue
        if section == "white" and line.startswith("- "):
            m = re.match(r"- `([A-Za-z0-9_.-]+) (\d[^`\s]*)` [\u2014-] (\S.*)$", line)
            if not m:
                bad.append("%s:%d: a whitelist line is - `name version` \u2014 why: %r" % (ALLOW, n, line))
            else:
                white[m.group(1)] = (m.group(2), m.group(3))
        elif section == "notyet" and line.startswith("- "):
            m = re.match(r"- (crate|daemon) `([A-Za-z0-9_.-]+)` [\u2014-] (\S.*)$", line)
            if not m:
                bad.append("%s:%d: a not-yet line is - crate|daemon `name` \u2014 the ticket that converts it: %r" % (ALLOW, n, line))
            else:
                (crates if m.group(1) == "crate" else daemons)[m.group(2)] = m.group(3)
        elif section == "abort" and line.startswith("|"):
            cells = [c.strip() for c in line.strip().strip("|").split("|")]
            if len(cells) == 2 and cells[1].isdigit():
                aborts[cells[0].strip("`")] = int(cells[1])
    return white, crates, daemons, aborts, bad


# ---------------------------------------------------------------------------------------------------------------------------------------------------------


def check(root, report=False):
    """The problems of the tree at `root` (a list of lines; empty is a pass), and the report lines."""
    errs, rep = [], []
    ws = Workspace(root)
    if PACKAGE not in ws.crates:
        return ["the workspace has no `%s` package" % PACKAGE], rep
    white, nycrates, nydaemons, table, bad = parse_allow(root)
    errs += bad
    for n_, why in list(nycrates.items()) + list(nydaemons.items()):
        ids = re.findall(r"\b[A-Z]{1,5}\d+\b", why)
        wdir = os.path.join(root, "work")
        if not ids:
            errs.append("not-yet row `%s` names no ticket (the one that converts it)" % n_)
        elif os.path.isdir(wdir):
            for i_ in ids:
                if not os.path.exists(os.path.join(wdir, i_ + ".md")):
                    errs.append("not-yet row `%s` names %s, which is not a work item (work/%s.md)" % (n_, i_, i_))
    rel = lambda p: os.path.relpath(p, root)

    pins = [os.path.join(root, d, "rust-toolchain.toml") for d in ("init", PACKAGE)]
    if all(os.path.exists(x) for x in pins) and read(pins[0]) != read(pins[1]):
        errs.append("daemons/rust-toolchain.toml differs from init/rust-toolchain.toml: `scripts/user_cargo.sh` installs init's pin, so the two must be the same file")

    # 1. the workspace crates in the closure
    want, third = ws.closure(PACKAGE)
    members = sorted(c for c in want if c != PACKAGE)
    rep.append("")  # the summary, filled in at the end
    linking = {}
    for c in members:
        if c == EXEMPT:
            continue
        cdir = ws.crates[c]["dir"]
        files = list(rust_files(os.path.join(cdir, "src")))
        lib = ws.crates[c]["man"].get("lib", {}).get("path")
        if lib and os.path.join(cdir, lib) not in files:
            files += list(rust_files(os.path.dirname(os.path.join(cdir, lib))))
        alloc, hatch, _ = scan(files)
        linking[c] = alloc
        if alloc and c not in nycrates:
            errs.append(
                "crate `%s` links alloc (%s%s) and is in the daemons' closure: convert it to `falloc`, or (a crate that is not yet converted) add"
                " `- crate `%s` \u2014 <the ticket that converts it>` to the not-yet list of %s" % (c, rel(alloc[0]), ", ..." if len(alloc) > 1 else "", c, ALLOW)
            )
        if hatch and c not in nycrates:
            errs.append("crate `%s` uses `into_box`, `from_box` or `try_to_vec` (%s): they hand out `alloc` types" % (c, rel(hatch[0])))
    for c in sorted(nycrates):
        if c not in want:
            errs.append("not-yet crate `%s` is not in the daemons' closure: take it off the list of %s" % (c, ALLOW))
        elif c != EXEMPT and not linking.get(c):
            errs.append("not-yet crate `%s` no longer links alloc: take it off the list of %s" % (c, ALLOW))
    if EXEMPT in nycrates:
        errs.append("`%s` is the one crate that links alloc by design; it is not on the not-yet list" % EXEMPT)

    # 2. the daemons' own files
    pdir = ws.crates[PACKAGE]["dir"]
    bins = sorted(rust_files(os.path.join(pdir, "src", "bin")))
    names = set()
    pman = ws.crates[PACKAGE]["man"]
    if "lib" in pman or "bin" in pman or os.path.exists(os.path.join(pdir, "src", "lib.rs")) or os.path.exists(os.path.join(pdir, "src", "main.rs")):
        errs.append("the `%s` package is its binaries in src/bin and the modules they include with `#[path]`: no `[lib]`, `[[bin]]`, src/lib.rs or src/main.rs" % PACKAGE)
    reached = set()
    for b in bins:
        reached.update(module_files(b))
    for f in rust_files(os.path.join(pdir, "src")):
        if f not in reached:
            errs.append("%s is not a daemon and no daemon includes it with `#[path]` (a plain `mod x;` is not followed): the check could not read what links it" % rel(f))
    for b in bins:
        d = os.path.splitext(os.path.basename(b))[0]
        names.add(d)
        alloc, hatch, aborts = scan(module_files(b))
        rep.append("daemon %-9s alloc=%-3s or_abort=%d%s" % (d, "yes" if alloc else "no", aborts, "  (not yet: %s)" % nydaemons[d] if d in nydaemons else ""))
        if alloc and d not in nydaemons:
            errs.append(
                "daemon `%s` links alloc (%s): use `falloc`, or (a daemon not yet converted) add `- daemon `%s` \u2014 <ticket>` to the not-yet list of %s"
                % (d, rel(alloc[0]), d, ALLOW)
            )
        if not alloc and d in nydaemons:
            errs.append("not-yet daemon `%s` no longer links alloc: take it off the list of %s" % (d, ALLOW))
        if hatch and d not in nydaemons:
            errs.append("daemon `%s` uses `into_box`, `from_box` or `try_to_vec` (%s): they hand out `alloc` types" % (d, rel(hatch[0])))
        if d not in table:
            errs.append("daemon `%s` has no row in the or_abort table of %s (it has %d sites)" % (d, ALLOW, aborts))
        elif aborts > table[d]:
            errs.append("daemon `%s` has %d `or_abort` sites, the table of %s says %d: each is a startup site to review; update the table in the same change" % (d, aborts, ALLOW, table[d]))
        elif aborts < table[d]:
            errs.append("daemon `%s` has %d `or_abort` sites, fewer than the table of %s says (%d): lower the table" % (d, aborts, ALLOW, table[d]))
    for d in sorted(set(nydaemons) | set(table)):
        if d not in names:
            errs.append("%s names daemon `%s`, which has no file in daemons/src/bin" % (ALLOW, d))

    # 3. the third-party crates
    pk = ws.third_party(third)
    for (name, ver), _ in sorted(pk.items()):
        w = white.get(name)
        if w is None:
            errs.append("third-party crate `%s %s` is in the daemons' closure and not on the whitelist of %s: justify it there, or do not depend on it" % (name, ver, ALLOW))
        elif w[0] != ver:
            errs.append("third-party crate `%s` is at %s in Cargo.lock and the whitelist of %s says %s: look at what changed, then write the new version" % (name, ver, ALLOW, w[0]))
    rep[0] = "closure of %s: %d workspace crates, %d third-party packages" % (PACKAGE, len(members), len(pk))
    for name, sigs in sorted(ws.sigs.items()):
        why = white.get(name, ("", ""))[1]
        for sig in sorted(sigs):
            if name in white and "[direct: %s]" % sig not in why:
                errs.append("third-party crate `%s` is asked for with %s and its whitelist line of %s does not say `[direct: %s]`: the line's reason (no alloc) holds for the features it was written for" % (name, sig, ALLOW, sig))
    have = {n for n, _ in pk}
    for n in sorted(white):
        if n not in have:
            rep.append("note: whitelisted `%s` is not in the closure (take it off %s)" % (n, ALLOW))
    rep.append("third-party: %s" % (", ".join("%s %s" % k for k in sorted(pk)) or "none"))
    if report:
        rep.append("workspace crates: %s" % ", ".join("%s%s" % (c, "*" if c in linking and linking[c] else "") for c in members))
    return errs, rep


# ---------------------------------------------------------------------------------------------------------------------------------------------------------
# The self-test: a small tree, then each fault planted in a copy of it.

LOCK = """# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "daemons"
version = "0.1.0"

[[package]]
name = "tp"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "tpleaf",
]

[[package]]
name = "tpleaf"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "unlisted"
version = "9.9.9"
source = "registry+https://github.com/rust-lang/crates.io-index"
"""

ALLOW_MD = """# The allow-list

## The third-party whitelist

- `tp 1.2.3` \u2014 [direct: default-features=off features=none] no alloc
- `tpleaf 0.1.0` \u2014 no alloc

## Not yet converted

- crate `old` \u2014 FA99
- daemon `d2` \u2014 FA98

## or_abort sites

| daemon | sites |
|---|---|
| d1 | 0 |
| d2 | 1 |
"""


def build(root, fault=None):
    def w(p, text):
        p = os.path.join(root, p)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w", encoding="utf-8") as f:
            f.write(text)

    members = ["daemons", "falloc", "good", "old", "bad", "gated"]
    w("Cargo.toml", "[workspace]\nmembers = [%s]\n" % ", ".join('"%s"' % m for m in members))
    lock = LOCK
    deps = '\ngood = { path = "../good" }\nfalloc = { path = "../falloc" }\nold = { path = "../old" }\ntp = { version = "1", default-features = false }\n'
    deps += 'gated = { path = "../gated", default-features = false }\n'
    tables = "\n[target.'cfg(any(loom, shuttle))'.dependencies]\nunlisted = \"9\"\n\n[target.'cfg(loom)'.dependencies]\nunlisted = \"9\"\n\n[dev-dependencies]\nbad = { path = \"../bad\" }\n"
    allow = ALLOW_MD
    d1 = "#![no_std]\nuse falloc::FVec;\nfn main() {}\n"
    d2 = 'extern crate alloc;\n#[path = "../m.rs"]\nmod m;\nfn main() { x.or_abort(); }\n'
    m = "// alloc:: in prose and \"alloc::vec\" in a string are nothing\nuse core::alloc::Layout;\n"
    good = "use falloc::FVec;\npub fn f() { let _ = core::alloc::Layout::new::<u8>(); }\n"
    gated_dep = '[dependencies]\nbad = { path = "../bad", optional = true }\n\n[features]\ndefault = []\nheap = ["dep:bad"]\n'
    if fault == "not-loom":
        tables += "\n[target.'cfg(not(loom))'.dependencies]\nbad = { path = \"../bad\" }\n"
    if fault == "ghost":
        deps += 'ghost = { path = "../ghost" }\n'
    if fault == "tp-features":
        deps = deps.replace('tp = { version = "1", default-features = false }', 'tp = { version = "1", default-features = false, features = ["std"] }')
    if fault == "left-closure":
        deps = deps.replace('old = { path = "../old" }\n', "")
    if fault in ("feature-slash", "feature-weak"):
        deps = deps.replace('default-features = false }\n', 'features = ["heap"] }\n', 1) if False else deps.replace('gated = { path = "../gated", default-features = false }', 'gated = { path = "../gated", features = ["heap"] }')
        gated_dep = '[dependencies]\nbad = { path = "../bad", optional = true }\n\n[features]\nheap = ["%s"]\n' % ("bad/extra" if fault == "feature-slash" else "bad?/extra")
    if fault == "alloc-crate":
        deps += 'bad = { path = "../bad" }\n'
    if fault == "feature-on":
        deps = deps.replace('gated = { path = "../gated", default-features = false }', 'gated = { path = "../gated", features = ["heap"] }')
    if fault == "unlisted-tp":
        deps += 'unlisted = "9"\n'
        lock = lock.replace(' "tpleaf",\n', ' "tpleaf",\n "unlisted",\n')
    if fault == "tp-version":
        lock = lock.replace('version = "1.2.3"', 'version = "1.2.4"')
    if fault == "alloc-daemon":
        d1 = "extern crate alloc;\n" + d1
    if fault == "alloc-daemon-use":
        d1 += "use alloc::vec::Vec;\n"
    if fault == "alloc-daemon-module":
        m += "use alloc::vec::Vec;\n"
        d1 = '#[path = "../m.rs"]\nmod m;\n' + d1
    if fault == "hatch":
        d1 += "fn g(v: &ChunkVec<u8>) { let _ = v.try_to_vec(); }\n"
    if fault == "string-comment":
        d1 = '#[path = "../m.rs"]\nmod m;\n' + d1
        m += "use alloc::vec::Vec;\n"
        d1 = d1.replace("fn main() {}", 'fn main() { let _s = "a/*b"; }')
        d1 = '#![no_std]\nfn first() { let _s = "a/*b"; }\n' + d1
    if fault == "stale-crate":
        allow = allow.replace("- crate `old` \u2014 FA99\n", "- crate `old` \u2014 FA99\n- crate `good` \u2014 FA97\n")
    if fault == "stale-daemon":
        d2 = '#[path = "../m.rs"]\nmod m;\nfn main() { x.or_abort(); }\n'
    if fault == "or-abort-rise":
        d2 += "fn h() { y.or_abort(); }\n"
    if fault == "or-abort-fall":
        d2 = d2.replace("x.or_abort()", "x")
    if fault == "old-clean":
        pass  # `old` listed and still linking alloc: passes
    if fault == "falloc-exempt":
        pass
    w("daemons/Cargo.toml", '[package]\nname = "daemons"\nversion = "0.1.0"\n\n[dependencies]' + deps + tables)
    w("daemons/src/bin/d1.rs", d1)
    w("daemons/src/bin/d2.rs", d2)
    w("daemons/src/m.rs", m)
    if fault == "unreached":
        w("daemons/src/extra.rs", "pub fn f() {}\n")
    if fault == "pins":
        w("init/rust-toolchain.toml", 'channel = "a"\n')
        w("daemons/rust-toolchain.toml", 'channel = "b"\n')
    w("falloc/Cargo.toml", '[package]\nname = "falloc"\nversion = "0.1.0"\n')
    w("falloc/src/lib.rs", "extern crate alloc;\npub struct FVec;\n")
    w("good/Cargo.toml", '[package]\nname = "good"\nversion = "0.1.0"\n\n[dependencies]\nfalloc = { path = "../falloc" }\n')
    w("good/src/lib.rs", good)
    w("old/Cargo.toml", '[package]\nname = "old"\nversion = "0.1.0"\n')
    w("old/src/lib.rs", "extern crate alloc;\nuse alloc::vec::Vec;\n" if fault != "old-gone" else "pub fn f() {}\n")
    w("bad/Cargo.toml", '[package]\nname = "bad"\nversion = "0.1.0"\n')
    w("bad/src/lib.rs", "extern crate alloc;\n")
    w("gated/Cargo.toml", '[package]\nname = "gated"\nversion = "0.1.0"\n\n' + gated_dep)
    w("gated/src/lib.rs", "pub fn f() {}\n")
    w("Cargo.lock", lock)
    w(ALLOW, allow)


def self_test():
    ok = True

    def run(fault):
        with tempfile.TemporaryDirectory() as t:
            build(t, fault)
            try:
                return check(t)[0]
            except Refuse as e:
                return [str(e)]

    def expect(fault, needle):
        nonlocal ok
        errs = run(fault)
        hit = [e for e in errs if needle in e]
        if needle is None and errs or needle is not None and not hit:
            print("alloc_check self-test: %s: expected %s, got %r" % (fault, "a pass" if needle is None else "an error naming %r" % needle, errs))
            ok = False
        elif needle is not None and len(errs) != len(hit):
            print("alloc_check self-test: %s: unrelated errors %r" % (fault, [e for e in errs if e not in hit]))
            ok = False

    expect(None, None)  # the clean tree passes: prose, strings, `core::alloc`, a `cfg(loom)` dependency, a dev-dependency and an unset feature are nothing
    expect("alloc-crate", "crate `bad` links alloc")
    expect("not-loom", "names loom or shuttle in a form")  # `cfg(not(loom))` is linked: refused, not skipped (only `cfg(loom)`, `cfg(shuttle)` and `any` of them are)
    expect("ghost", "not a workspace member")
    expect("tp-features", "[direct: default-features=off features=std]")
    expect("left-closure", "not-yet crate `old` is not in the daemons' closure")
    expect("feature-slash", "crate `bad` links alloc")  # `dep/feature` turns an optional dependency on
    expect("feature-weak", None)  # `dep?/feature` does not
    expect("string-comment", "daemon `d1` links alloc")  # `/*` in a string is not a comment that hides a `#[path]` module
    expect("unreached", "no daemon includes it")
    expect("pins", "differs from init/rust-toolchain.toml")
    expect("feature-on", "crate `bad` links alloc")
    expect("unlisted-tp", "`unlisted 9.9.9`")
    expect("tp-version", "`tp` is at 1.2.4")
    expect("alloc-daemon", "daemon `d1` links alloc")
    expect("alloc-daemon-use", "daemon `d1` links alloc")
    expect("alloc-daemon-module", "daemon `d1` links alloc")  # a module the daemon includes with #[path]
    expect("hatch", "daemon `d1` uses `into_box`")
    expect("stale-crate", "not-yet crate `good` no longer links alloc")
    expect("old-gone", "not-yet crate `old` no longer links alloc")
    expect("stale-daemon", "not-yet daemon `d2` no longer links alloc")
    expect("or-abort-rise", "daemon `d2` has 2 `or_abort` sites")
    expect("or-abort-fall", "fewer than the table")

    # the small TOML reader against tomllib, on this repository's manifests and lock, where the interpreter has both
    try:
        import tomllib
    except ImportError:
        tomllib = None
    if tomllib:
        n = 0
        for dp, dn, fn in os.walk(ROOT):
            dn[:] = [d for d in dn if d not in ("target", ".git", "third_party", "node_modules", "worktrees")]
            for f in fn:
                if f in ("Cargo.toml", "Cargo.lock"):
                    text = read(os.path.join(dp, f))
                    if mini_toml(text) != tomllib.loads(text):
                        print("alloc_check self-test: the small TOML reader disagrees with tomllib on", os.path.join(dp, f))
                        ok = False
                    n += 1
        if not n:
            ok = False
    print("alloc_check self-test:", "ok" if ok else "FAILED")
    return 0 if ok else 1


def main(argv):
    if argv[1:] == ["--self-test"]:
        return self_test()
    if argv[1:] not in ([], ["--report"]):
        print(__doc__)
        return 2
    try:
        errs, rep = check(ROOT, report=bool(argv[1:]))
    except Refuse as e:
        print(e)
        return 1
    for line in rep if argv[1:] else [r for r in rep if r.startswith("note")]:
        print(line)
    if errs:
        print("alloc_check: the daemons' closure breaks the rule of docs/reference/ALLOC-ALLOW.md (OD422):")
        for e in errs:
            print("  -", e)
        return 1
    print("alloc_check: ok (%s)" % rep[0])
    return 0


if __name__ == "__main__":
    with contextlib.suppress(BrokenPipeError):
        sys.exit(main(sys.argv))
