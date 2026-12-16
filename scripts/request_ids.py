"""The request inventory check (T296, OD189, OD193): every request of every protocol of the `proto` crate is in
docs/reference/REQUEST-IDS.md with how it is made safe to repeat after a timeout, and the document and the `REQUESTS` tables the
servers use say the same.

What counts as a request: an operation constant of a protocol module that has replies (`pub const <NAME>: u16` in `file::op` and
`net::op`, `pub const OP_<NAME>: u16` in `blk`, `devmgr`, `launch`, `spawn`, `console` (control), `clock` and `random`), and the
client-to-stack messages of the network's endpoint channel (`net::ep`, kinds below 0x80). The document names each as
`module::NAME` (`net::ep::SEND_UDP` for an endpoint message) in the first column of a table row whose second column is one of
`read-only`, `idempotent`, `id` or `no reply`.
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DOC = "docs/reference/REQUEST-IDS.md"

# protocol module -> (source file, regex of the constant names that are requests, name prefix to strip)
MODULES = {
    "file": ("proto/src/file.rs", "op"),
    "net": ("proto/src/net.rs", "op"),
    "blk": ("proto/src/blk.rs", None),
    "devmgr": ("proto/src/devmgr.rs", None),
    "launch": ("proto/src/launch.rs", None),
    "spawn": ("proto/src/spawn.rs", None),
    "console": ("proto/src/console.rs", None),
    "clock": ("proto/src/clock.rs", None),
    "random": ("proto/src/random.rs", None),
    "memd": ("proto/src/memd.rs", None),
}
# Modules of `proto` that define no request: the startup message, the boot image layout, the line discipline, the retry helpers.
NON_REQUEST = {"lib", "startup", "bootimg", "tty", "retry", "procfs", "netledger"}
MISMATCH = []
CLASSES = {"read-only", "idempotent", "id", "no reply"}


def read(path):
    with open(os.path.join(ROOT, path), encoding="utf-8") as f:
        return f.read()


def submodule(src, name):
    """The text of `pub mod <name> { ... }` (brace-matched)."""
    m = re.search(r"pub mod %s \{" % name, src)
    if not m:
        return ""
    depth, i = 1, m.end()
    while depth and i < len(src):
        depth += {"{": 1, "}": -1}.get(src[i], 0)
        i += 1
    return src[m.end():i]


def source_requests():
    """Every request the proto sources define: a set of `module::NAME`."""
    found = set()
    for mod, (path, sub) in MODULES.items():
        src = read(path)
        if sub:
            body = submodule(src, sub)
            for m in re.finditer(r"pub const ([A-Z_0-9]+): u16 = \d+;", body):
                found.add(f"{mod}::{m.group(1)}")
        else:
            for m in re.finditer(r"^pub const (OP_[A-Z_0-9]+): u16 = \d+;", src, re.M):
                found.add(f"{mod}::{m.group(1)}")
    for m in re.finditer(r"pub const (OP_[A-Z_0-9]+): u16 = \d+;", submodule(read("proto/src/console.rs"), "term")):
        found.add(f"console::term::{m.group(1)}")
    net = read("proto/src/net.rs")
    for m in re.finditer(r"pub const ([A-Z_0-9]+): u8 = (0x[0-9a-fA-F]+|\d+);", submodule(net, "ep")):
        if int(m.group(2), 0) < 0x80:
            found.add(f"net::ep::{m.group(1)}")
    return found


def doc_rows():
    """`module::NAME` -> class, from the tables of the document."""
    rows = {}
    for line in read(DOC).splitlines():
        m = re.match(r"\|\s*`([a-z]+(?:::[a-z]+)?::[A-Z_0-9]+)`\s*\|\s*([a-z -]+?)\s*\|", line)
        if m:
            rows[m.group(1)] = m.group(2)
    return rows


def rust_tables():
    """The `REQUESTS` tables of the sources: `module::NAME` -> class word."""
    out = {}
    word = {"ReadOnly": "read-only", "Idempotent": "idempotent", "Id": "id", "NoReply": "no reply"}
    for mod, (path, _) in MODULES.items():
        src = read(path)
        for m in re.finditer(r'\(\s*"([a-z:]+::[A-Z_0-9]+)",\s*([A-Za-z_:0-9]+),\s*Retry::(\w+),?\s*\)', src):
            out[m.group(1)] = word[m.group(3)]
            tok = m.group(2).split("::")[-1]
            if tok != m.group(1).split("::")[-1]:
                MISMATCH.append(f"proto: the REQUESTS row {m.group(1)} names the constant {m.group(2)}")
    return out


def problems():
    if not os.path.exists(os.path.join(ROOT, DOC)):
        return [f"{DOC} is missing (T296)"]
    errs = []
    for f in sorted(os.listdir(os.path.join(ROOT, "proto/src"))):
        stem = f[:-3] if f.endswith(".rs") else None
        if stem and stem not in MODULES and stem not in NON_REQUEST:
            errs.append(f"proto/src/{f}: a module of proto that is neither in scripts/request_ids.py MODULES nor in NON_REQUEST (T296)")
    src = source_requests()
    rows = doc_rows()
    tables = rust_tables()
    errs.extend(MISMATCH)
    for name in sorted(src):
        if name not in rows:
            errs.append(f"{DOC}: the request {name} of proto is not in the inventory (T296)")
        if name not in tables:
            errs.append(f"proto: the request {name} is not in its module's REQUESTS table (T296)")
    for name, cls in sorted(rows.items()):
        if cls not in CLASSES:
            errs.append(f"{DOC}: {name} has the class {cls!r}; one of {sorted(CLASSES)}")
        if name not in src:
            errs.append(f"{DOC}: {name} is listed but proto has no such request")
        elif name in tables and tables[name] != cls:
            errs.append(f"{DOC}: {name} is {cls} but proto's REQUESTS table says {tables[name]}")
    for name in sorted(tables):
        if name not in src:
            errs.append(f"proto: REQUESTS lists {name}, which is not a request constant")
    return errs


if __name__ == "__main__":
    ps = problems()
    for p in ps:
        print(p)
    sys.exit(1 if ps else 0)
