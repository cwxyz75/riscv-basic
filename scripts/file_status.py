"""The file-protocol status check (T298, OD206): every status of `proto::file::status` is a row of docs/reference/FILE-STATUS.md, a row's
number is the constant's, a row names no status the crate lacks, the errno of a row is the one libc's `errno_of` gives, and the servers
of a row are the file-protocol servers of daemons/src/bin that name the constant.

`python3 scripts/file_status.py --self-test` plants each fault in a copy of the inputs and checks that it is reported.
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DOC = "docs/reference/FILE-STATUS.md"
PROTO = "proto/src/file.rs"
LIBC = "libc/src/fd.rs"
# The servers that speak the file protocol (the others use their own status modules).
SERVERS = ["devd", "fsd", "launcher", "memfsd", "procd", "registryd"]
ERRNO = {"ENOENT": 2, "EEXIST": 17, "ENOTEMPTY": 39, "EISDIR": 21, "ENOTDIR": 20, "ENAMETOOLONG": 36, "EDQUOT": 122, "EINVAL": 22,
         "EIO": 5, "ELOOP": 40, "EILSEQ": 84, "ENOSPC": 28, "ENOEXEC": 8, "E2BIG": 7, "EDEADLK": 35, "EAGAIN": 11, "ENOLCK": 37, "ENXIO": 6, "ETXTBSY": 26}


def read(path, root):
    with open(os.path.join(root, path), encoding="utf-8") as f:
        return f.read()


def constants(src):
    m = re.search(r"pub mod status \{", src)
    if not m:
        return {}
    depth, i = 1, m.end()
    while depth and i < len(src):
        depth += {"{": 1, "}": -1}.get(src[i], 0)
        i += 1
    return {n: int(v) for n, v in re.findall(r"pub const ([A-Z_]+): i32 = (-?\d+);", src[m.end():i])}


def libc_errnos(src):
    """status name -> errno number, from the arms of `errno_of` (`ps::A | ... => N`)."""
    m = re.search(r"fn errno_of\(status: i32\) -> c_int \{(.*?)\n\}\n", src, re.S)
    out = {}
    if not m:
        return out
    arm_re = r"((?:ps::[A-Z_]+|LOOP)(?:\s*\|\s*(?:ps::[A-Z_]+|LOOP))*)\s*=>\s*(\d+)"
    for arm in re.finditer(arm_re, m.group(1)):
        for name in re.findall(r"ps::([A-Z_]+)", arm.group(1)):
            out[name] = int(arm.group(2))
    return out


# fsd and memfsd answer through the `fileserver` crate's handler (STR8): what it names, both name
SHARED = ["fileserver/src/lib.rs"]
SHARED_BY = ["fsd", "memfsd"]


def server_files(s):
    return ["daemons/src/bin/%s.rs" % s] + (SHARED if s in SHARED_BY else [])


def server_uses(name, root):
    out = []
    for s in SERVERS:
        files = [p for p in server_files(s) if os.path.exists(os.path.join(root, p))]
        if any(re.search(r"\bstatus::%s\b" % name, read(p, root)) for p in files):
            out.append(s)
    return out


def problems(root=ROOT):
    if not os.path.exists(os.path.join(root, DOC)):
        return [f"{DOC} is missing (T298)"]
    consts = constants(read(PROTO, root))
    errnos = libc_errnos(read(LIBC, root))
    rows = {}
    errs = []
    row_re = r"\|\s*(-?\d+)\s*\|\s*`([A-Z_]+)`\s*\|[^|]*\|\s*`(E[A-Z0-9]+)` (\d+)\s*\|([^|]*)\|\s*$"
    for line in read(DOC, root).splitlines():
        m = re.match(row_re, line)
        if m:
            servers = [s.strip() for s in m.group(5).split(",") if s.strip()]
            rows[m.group(2)] = (int(m.group(1)), m.group(3), int(m.group(4)), servers)
    for name, num in sorted(consts.items()):
        if name not in rows:
            errs.append(f"{DOC}: the status {name} ({num}) of proto::file::status is not listed (T298)")
    for name, (num, en, eno, servers) in sorted(rows.items()):
        if name not in consts:
            errs.append(f"{DOC}: {name} is listed but proto::file::status has no such status")
            continue
        if consts[name] != num:
            errs.append(f"{DOC}: {name} is listed as {num} but the constant is {consts[name]}")
        want = errnos.get(name, 5)
        if eno != want:
            errs.append(f"{DOC}: {name} says errno {eno} but libc's errno_of gives {want}")
        if ERRNO.get(en) != eno:
            errs.append(f"{DOC}: {name}: the errno name {en} is not number {eno}")
        used = server_uses(name, root)
        if sorted(servers) != used:
            errs.append(f"{DOC}: {name} lists the servers {sorted(servers)} but {used} name it")
    return errs


def self_test():
    """Plant each fault in a scratch copy of the inputs; the check must report it (and nothing on the clean copy)."""
    import shutil
    import tempfile
    files = [DOC, PROTO, LIBC] + SHARED + ["daemons/src/bin/%s.rs" % s for s in SERVERS]
    faults = [
        ("a status missing from the document", DOC, "| -117 | `NO_SPACE`", "| -117 | `NO_SPACE_X`", "NO_SPACE"),
        ("a wrong number", DOC, "| -105 | `NAME_TOO_LONG`", "| -999 | `NAME_TOO_LONG`", "listed as -999"),
        ("a status the crate lacks", DOC, "## Notes", "| -150 | `GHOST` | x. | `EIO` 5 | fsd |\n\n## Notes", "no such status"),
        ("an errno name that is not its number", DOC, "`ENOSPC` 28", "`ENOENT` 28", "is not number"),
        ("a wrong errno", DOC, "`ENOSPC` 28", "`ENOMEM` 12", "errno 12"),
        ("a wrong server list", DOC, "| `EEXIST` 17 | devd, fsd, memfsd, registryd |", "| `EEXIST` 17 | devd, fsd, memfsd |", "lists the servers"),
        ("a libc mapping that moved", LIBC, "ps::NO_SPACE => 28", "ps::NO_SPACE => 27", "libc's errno_of gives 27"),
        ("a new constant", PROTO, "pub const NO_SPACE: i32 = -117;", "pub const NO_SPACE: i32 = -117;\n    pub const NEW_ONE: i32 = -118;", "NEW_ONE"),
    ]
    bad = 0
    with tempfile.TemporaryDirectory() as tmp:
        def fresh():
            for f in files:
                dst = os.path.join(tmp, f)
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                shutil.copy(os.path.join(ROOT, f), dst)
        fresh()
        if problems(tmp):
            print("self-test: the clean copy is not clean:", problems(tmp))
            bad += 1
        for what, f, old, new, expect in faults:
            fresh()
            p = os.path.join(tmp, f)
            text = read(f, tmp)
            if old not in text:
                print(f"self-test: cannot plant {what!r}: {old!r} not found")
                bad += 1
                continue
            with open(p, "w", encoding="utf-8") as fh:
                fh.write(text.replace(old, new, 1))
            if not any(expect in e for e in problems(tmp)):
                print(f"self-test: {what!r} was not reported")
                bad += 1
    return bad


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        sys.exit(1 if self_test() else 0)
    ps = problems()
    for p in ps:
        print(p)
    sys.exit(1 if ps else 0)
