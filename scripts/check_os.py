#!/usr/bin/env python3
"""The `os` crate and the programs on it against `libos.so` (DL6). No build and no compiler:

* every export `os/src/ffi.rs` declares is listed in `libos/symbols.txt` at `LIBOS_1`, and its signature is the one the library defines (by shape:
  every pointer is a pointer, every integer has its width);
* `libc/include/os.h` is as `--write` writes it from the library's `os_*` definitions (and the start);
* the programs under `apps/` depend on `os` and on pure crates whose own dependencies reach none of `rt`, `proto`, `svc`, `oslibc` or `libsys`, and
  name none of them; `os` itself depends on `falloc` alone (a dynamic program's closure, DL8);
* the programs that stay in `init/` are the ones `docs/reference/LIBOS-ABI.md` lists, each with its reason (DL8), and no other.

`check_os.py`, `--write` after a change of an `os_*` definition, `--self-test` (planted faults must be reported)."""
import glob
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FFI = os.path.join(ROOT, "os", "src", "ffi.rs")
SYMBOLS = os.path.join(ROOT, "libos", "symbols.txt")
HEADER = os.path.join(ROOT, "libc", "include", "os.h")
START = "__libos_start_main"
REFERENCE = os.path.join(ROOT, "docs", "reference", "LIBOS-ABI.md")
LIST_HEADING = "## The programs of `init/`"
TOOLS_HEADING = "## The tools of the system set"
# what no program written on `os` may reach
FORBIDDEN = ("rt", "proto", "svc", "oslibc", "libsys")
# (a dependency the walk cannot follow: refused)
WORKSPACE = "a `workspace = true` dependency"

WIDTH = {
    "c_int": "i32", "i32": "i32", "c_uint": "u32", "u32": "u32", "c_long": "i64", "i64": "i64", "isize": "i64", "usize": "u64", "u64": "u64",
    "c_char": "u8", "u8": "u8", "Main": "fn", "!": "!", "": "()",
}
FN = re.compile(r"\bfn\s+(\w+)\s*\(")
DEFINED = re.compile(r'#\[no_mangle\]\s*(?:#\[[^\]]*\]\s*)*(?:///[^\n]*\n\s*)*pub\s+(?:unsafe\s+)?(?:extern\s+"C"\s+fn\s+(\w+)\s*\(|static\s+(?:mut\s+)?(\w+)\s*:)')


def closing(text, at):
    """The index of the parenthesis that closes the one before `at`."""
    depth = 1
    while depth:
        depth += {"(": 1, ")": -1}.get(text[at], 0)
        at += 1
    return at - 1


def split_params(text):
    out, depth, last = [], 0, 0
    for i, c in enumerate(text):
        depth += {"(": 1, "<": 1, "[": 1, ")": -1, "]": -1}.get(c, 0)
        if c == ">" and text[i - 1] != "-":
            depth -= 1
        if c == "," and depth == 0:
            out.append(text[last:i])
            last = i + 1
    out.append(text[last:])
    return [p.split(":", 1) for p in (x.strip() for x in out) if p]


def signature(text, at):
    """(parameters [(name, type)], return type) of the `fn` whose parameter list starts at `at`."""
    end = closing(text, at)
    params = [(n.strip(), t.strip()) for n, t in split_params(re.sub(r"//[^\n]*", "", text[at:end]))]
    ret = re.match(r"\s*(?:->\s*([^{;]+?))?\s*(?:where[^{]*)?[{;]", text[end + 1 :])
    return params, (ret.group(1) or "").strip() if ret else "?"


def shape(t):
    if t.startswith(("*const", "*mut", "&", "Option<&")):
        return "ptr"
    if t.startswith(("extern", "unsafe extern", "Option<extern", "Option<unsafe extern")):
        return "fn"
    return WIDTH.get(t.split("::")[-1], t.split("::")[-1])


def declared(ffi):
    """{name: signature or None for a static} of the `extern "C"` block."""
    block = ffi[ffi.index('extern "C" {') :]
    out = {}
    for m in FN.finditer(block):
        out[m.group(1)] = signature(block, m.end())
    for m in re.finditer(r"pub\s+static\s+(?:mut\s+)?(\w+)\s*:", block):
        out[m.group(1)] = None
    return out


def defined(sources):
    """{name: signature or None for a static} of the `#[no_mangle]` definitions."""
    out = {}
    for text in sources:
        for m in DEFINED.finditer(text):
            if m.group(1):
                out[m.group(1)] = signature(text, m.end())
            else:
                out[m.group(2)] = None
        for m in re.finditer(r'#\[export_name = "(\w+)"\]\s*pub\s+static\b', text):
            out[m.group(1)] = None
    return out


def library_sources():
    return [open(p).read() for p in sorted(glob.glob(os.path.join(ROOT, "libc", "src", "**", "*.rs"), recursive=True))]


def declaration_problems(ffi, sources, symbols):
    listed = {l.strip() for l in symbols.splitlines()}
    have = defined(sources)
    bad = []
    names = declared(ffi)
    if not names:
        return ["os/src/ffi.rs declares nothing: it was not read"]
    for name, sig in names.items():
        if f"{name}@LIBOS_1" not in listed:
            bad.append(f"os declares {name}, which libos/symbols.txt does not list at LIBOS_1")
        if name not in have:
            bad.append(f"os declares {name}, which the C library's sources do not define")
            continue
        mine, theirs = sig, have[name]
        flat = lambda s: None if s is None else ([shape(t) for _, t in s[0]], shape(s[1]))
        if flat(mine) != flat(theirs):
            bad.append(f"os declares {name} as {flat(mine)}, the library defines it as {flat(theirs)}")
    return bad


# the numbers `os` copies from the headers
CONSTANT = re.compile(
    r"^const ((?:O|SEEK|AF|SOCK|EAI|F|E|SOL|SO|SHUT|MSG|SOMAXCONN|POLL|EPOLL|EPOLLCTL|CLOCK|RLIMIT|S|DT)_?\w*):\s*\w+\s*=\s*(-?\w+(?:\s*<<\s*\d+)?);",
    re.M,
)
DEFINE = re.compile(r"^#define\s+(\w+)\s+\(?(-?(?:0x[0-9A-Fa-f]+|\d+)u?(?:\s*<<\s*\d+)?)\)?\s*(?:/\*.*)?$", re.M)


def number(text):
    if "<<" in text:
        a, b = text.split("<<")
        return number(a.strip()) << number(b.strip())
    text = text.replace("_", "").rstrip("u")
    sign, text = (-1, text[1:]) if text.startswith("-") else (1, text)
    if text.startswith("0o"):
        return sign * int(text[2:], 8)
    if len(text) > 1 and text[0] == "0" and text[1].isdigit():
        return sign * int(text, 8)
    return sign * int(text, 0)


def constant_problems(sources, headers):
    have = {name: number(v) for text in headers for name, v in DEFINE.findall(text)}
    bad, seen = [], 0
    for text in sources:
        for name, value in CONSTANT.findall(text):
            seen += 1
            if have.get(name) != number(value):
                bad.append(f"os has {name} = {value}, the headers {have.get(name)}")
    return bad if seen else ["no constant of os was read"]


def fields(text, name):
    """The field shapes of `struct name`."""
    body = re.search(r"struct\s+" + name + r"\s*\{(.*?)\n\}", text, re.S)
    if not body:
        return None
    return [shape(t.strip().rstrip(",")) for t in re.findall(r"^\s*(?:pub(?:\(crate\))?\s+)?\w+\s*:\s*([^\n]+?),?$", body.group(1), re.M)]


# the structures `os` passes to the library, which has them under the same names
STRUCTS = ("AddrInfo", "Stat", "Dirent", "PollFd", "EpollEvent", "Timespec")


def struct_problems(ffi, sources, names=STRUCTS):
    bad = []
    for name in names:
        theirs = [f for f in (fields(t, name) for t in sources) if f]
        mine = fields(ffi, name)
        if not mine or mine not in theirs:
            bad.append(f"os's {name} is {mine}, the library's {theirs}")
    return bad


def c_type(t):
    known = {"c_int": "int", "usize": "size_t", "*const u8": "const char *", "!": "void", "Main": "int (*)(int, char **, char **)", "": "void"}
    if t not in known:
        raise ValueError(f"os.h: no C type for {t!r}: add it to c_type")
    return known[t]


def header(sources):
    have = defined(sources)
    lines = []
    for name in sorted(n for n in have if n.startswith("os_") or n == START):
        params, ret = have[name]
        args = []
        for pname, t in params:
            c = c_type(t)
            args.append(c.replace("(*)", f"(*{pname})") if "(*)" in c else c + ("" if c.endswith("*") else " ") + pname)
        lines.append(("_Noreturn " if ret == "!" else "") + f"{c_type(ret)} {name}({', '.join(args) or 'void'});")
    return (
        "/* Written by scripts/check_os.py --write from the library's definitions: do not edit. The calls libos.so has and POSIX does not\n"
        "   (docs/reference/LIBOS-ABI.md). A call answers 0 or a negative kernel status. */\n"
        "#ifndef _OS_H\n#define _OS_H\n\n#include <stddef.h>\n\n" + "\n".join(lines) + "\n\n#endif\n"
    )


def dependencies(manifest):
    """{name: (the line, its path or None)} of every dependency table of a Cargo.toml but the dev ones."""
    deps, table = {}, None
    for line in manifest.splitlines():
        line = line.strip()
        if line.startswith("["):
            table = line
            # (`[dependencies.NAME]`)
            m = re.match(r"\[(?:target\.[^]]*\.)?(?:build-)?dependencies\.([\w-]+)\]", table)
            if m:
                deps[m.group(1)] = (table, None)
        elif table and "dev-dependencies" not in table and "dependencies" in table and line and not line.startswith("#"):
            m = re.match(r"\[(?:target\.[^]]*\.)?(?:build-)?dependencies\.([\w-]+)\]", table)
            if m:
                p = re.match(r'path\s*=\s*"([^"]+)"', line)
                if p:
                    deps[m.group(1)] = (line, p.group(1))
                elif re.match(r"workspace\s*=\s*true", line):
                    deps[m.group(1)] = (line, None)
            elif "=" in line:
                name = line.split("=")[0].strip().split(".")[0]
                p = re.search(r'\bpath\s*=\s*"([^"]+)"', line)
                renamed = re.search(r'\bpackage\s*=\s*"([^"]+)"', line)
                deps[renamed.group(1) if renamed else name] = (line, p.group(1) if p else None)
    return deps


def reached(directory, manifests):
    """The names of every crate the crate in `directory` depends on, through path dependencies. `manifests`: {directory: Cargo.toml text}, which
    is read from the tree for a directory it does not hold."""
    seen, names, todo = set(), set(), [directory]
    while todo:
        at = todo.pop()
        if at in seen:
            continue
        seen.add(at)
        if at not in manifests:
            manifests[at] = open(os.path.join(ROOT, at, "Cargo.toml")).read()
        # (the crate's own name: a dependency may be renamed where it is taken)
        own = re.search(r'^\[package\][^\[]*?^name\s*=\s*"([^"]+)"', manifests[at], re.M)
        if own and at != directory:
            names.add(own.group(1))
        for name, (line, path) in dependencies(manifests[at]).items():
            names.add(name)
            if re.search(r"\bworkspace\s*=\s*true", line):
                names.add(WORKSPACE)
            if path:
                todo.append(os.path.normpath(os.path.join(at, path)))
    return names


def package_name(directory, manifests):
    if directory not in manifests:
        manifests[directory] = open(os.path.join(ROOT, directory, "Cargo.toml")).read()
    own = re.search(r'^\[package\][^\[]*?^name\s*=\s*"([^"]+)"', manifests[directory], re.M)
    return {own.group(1)} if own else set()


def closure_problems(manifests, sources):
    """`manifests`: {directory: Cargo.toml text} (`apps`, `os`, and any the walk should not read from the tree), `sources`: {path: a program's
    source}."""
    bad = []
    for name, (_, path) in dependencies(manifests["apps"]).items():
        if name == "os":
            continue
        if name in FORBIDDEN:
            bad.append(f"apps/Cargo.toml: depends on {name}")
        elif path:
            # (`[name]` is seen by walking from `apps`: the crate's own name too)
            through = (reached(os.path.normpath(os.path.join("apps", path)), manifests) | package_name(os.path.normpath(os.path.join("apps", path)), manifests)) & set(FORBIDDEN + (WORKSPACE,))
            bad += [f"apps/Cargo.toml: {name} depends on {d}" for d in sorted(through)]
        else:
            bad.append(f"apps/Cargo.toml: {name} is not a crate of this repository")
    bad += [f"os/Cargo.toml: depends on {d} (a dynamic program's closure is `os` and `falloc`)" for d in dependencies(manifests["os"]) if d != "falloc"]
    for path, text in sources.items():
        code = re.sub(r"//[^\n]*", "", text)
        names = "|".join(FORBIDDEN)
        for m in re.finditer(rf"\b({names})\s*::|extern\s+crate\s+({names})\b|\buse\s+({names})\b", code):
            bad.append(f"{path}: names {m.group(1) or m.group(2) or m.group(3)}")
    if not sources:
        bad.append("apps/ has no source: nothing was read")
    return bad


def list_problems(reference, programs, heading=LIST_HEADING, package="init"):
    """The programs of `package/src/bin/` (`programs`, their names) against the table of the reference document under `heading`."""
    if heading not in reference:
        return [f"{heading!r} is not in docs/reference/LIBOS-ABI.md"]
    section = reference.split(heading, 1)[1].split("\n## ", 1)[0]
    listed = {}
    for m in re.finditer(r"^\|\s*`(\w+)`\s*\|\s*([^|]*?)\s*\|\s*$", section, re.M):
        listed[m.group(1)] = m.group(2)
    bad = [f"{package}/src/bin/{p}.rs: not in the list of LIBOS-ABI.md (a program that is not listed is written on `os`, under apps/)" for p in sorted(set(programs) - set(listed))]
    bad += [f"LIBOS-ABI.md lists {p}, which is not in {package}/src/bin/" for p in sorted(set(listed) - set(programs))]
    bad += [f"LIBOS-ABI.md gives no reason for {p}" for p, why in sorted(listed.items()) if not why]
    return bad


def programs_of(package):
    at = os.path.join(ROOT, package, "src", "bin")
    names = {os.path.basename(p)[:-3] for p in glob.glob(os.path.join(at, "*.rs"))}
    names |= {os.path.basename(os.path.dirname(p)) for p in glob.glob(os.path.join(at, "*", "main.rs"))}
    # (and what the manifest declares itself)
    manifest = open(os.path.join(ROOT, package, "Cargo.toml")).read()
    names |= set(re.findall(r'^\[\[bin\]\][^\[]*?^name\s*=\s*"([^"]+)"', manifest, re.M))
    return sorted(names)


def tree():
    rel = lambda p: os.path.relpath(p, ROOT)
    manifests = {d: open(os.path.join(ROOT, d, "Cargo.toml")).read() for d in ("apps", "os")}
    sources = {rel(p): open(p).read() for p in glob.glob(os.path.join(ROOT, "apps", "src", "**", "*.rs"), recursive=True)}
    return manifests, sources


def self_test():
    lib = ['#[no_mangle]\npub unsafe extern "C" fn read(fd: c_int, b: *mut u8, n: usize) -> isize {\n}\n#[no_mangle]\npub unsafe extern "C" fn os_panic(t: *const u8, len: usize) -> ! {\n}']
    ffi = 'extern "C" {\n pub fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;\n}'
    symbols = "read@LIBOS_1\n"
    assert declaration_problems(ffi, lib, symbols) == [], declaration_problems(ffi, lib, symbols)
    for ffi_, symbols_, word in (
        (ffi, "", "does not list"),
        (ffi, "read@LIBOS_PRIVATE\n", "does not list"),
        (ffi.replace("fn read", "fn reed"), "reed@LIBOS_1\n", "do not define"),
        (ffi.replace("fd: c_int", "fd: usize"), symbols, "defines it as"),
        (ffi.replace("-> isize", "-> c_int"), symbols, "defines it as"),
        (ffi.replace(", n: usize", ""), symbols, "defines it as"),
        ('extern "C" {\n}', symbols, "not read"),
    ):
        assert any(word in m for m in declaration_problems(ffi_, lib, symbols_)), (word, declaration_problems(ffi_, lib, symbols_))
    assert "_Noreturn void os_panic(const char *t, size_t len);" in header(lib), header(lib)
    ok = {
        "apps": '[dependencies]\nos = { path = "../os" }\npure = { path = "../pure" }\n',
        "os": '[dependencies]\nfalloc = {}\n',
        "pure": '[dependencies]\nfalloc = { path = "../falloc" }\n[dev-dependencies]\nrt = { path = "../rt" }\n',
        "falloc": "[dependencies]\n",
    }
    src = {"apps/src/a.rs": "use os::Args; // rt::x in a comment\n"}
    assert closure_problems(dict(ok), src) == [], closure_problems(dict(ok), src)
    for manifests, sources, word in (
        ({**ok, "apps": ok["apps"] + 'rt = { path = "../rt" }\n'}, src, "depends on rt"),
        ({**ok, "apps": ok["apps"] + 'libc = "1"\n'}, src, "not a crate of this repository"),
        ({**ok, "pure": '[dependencies]\nmiddle = { path = "../middle" }\n', "middle": '[dependencies]\nproto = { path = "../proto" }\n', "proto": ""}, src, "depends on proto"),
        ({**ok, "pure": '[dependencies.svc]\npath = "../svc"\n', "svc": ""}, src, "depends on svc"),
        ({**ok, "pure": '[dependencies]\nx = { path = "../x", package = "rt" }\n', "x": ""}, src, "depends on rt"),
        ({**ok, "pure": '[dependencies.wire]\npackage = "odd"\npath = "../odd"\n', "odd": '[package]\nname = "svc"\n'}, src, "depends on svc"),
        ({**ok, "pure": "[dependencies]\nhelper.workspace = true\n"}, src, "workspace = true"),
        ({**ok, "os": "[dependencies]\nrt = {}\n"}, src, "depends on rt"),
        (ok, {"apps/src/a.rs": "fn f() { rt::sys::exit(0) }"}, "names rt"),
        (ok, {"apps/src/a.rs": "use proto::file::rights;"}, "names proto"),
        (ok, {}, "nothing was read"),
    ):
        got = closure_problems(dict(manifests), sources)
        assert any(word in m for m in got), (word, got)
    doc = "x\n" + LIST_HEADING + "\n\n| program | why |\n|---|---|\n| `sh` | the shell |\n\n## Next\n| `ls` | not in the section |\n"
    assert list_problems(doc, ["sh"]) == [], list_problems(doc, ["sh"])
    for reference, programs, word in (
        (doc, ["sh", "ls"], "not in the list"),
        (doc, [], "which is not in init/src/bin"),
        (doc.replace("the shell", ""), ["sh"], "no reason"),
        ("no heading", ["sh"], "is not in docs"),
    ):
        got = list_problems(reference, programs)
        assert any(word in m for m in got), (word, got)
    headers = ["#define O_CREAT 0x40\n#define EAI_AGAIN (-3)\n#define O_CLOEXEC 02000000\n"]
    good = "const O_CREAT: c_int = 0x40;\nconst EAI_AGAIN: c_int = -3;\nconst O_CLOEXEC: c_int = 0o2000000;\n"
    assert constant_problems([good], headers) == [], constant_problems([good], headers)
    shifted = "const EPOLLET: u32 = 1 << 31;\nconst EPOLLIN: u32 = 0x001;\n"
    assert constant_problems([shifted], ["#define EPOLLET (1u << 31)\n#define EPOLLIN 0x001u\n"]) == []
    assert constant_problems([shifted], ["#define EPOLLET (1u << 30)\n#define EPOLLIN 0x001u\n"])
    for bad in (good.replace("0x40", "0x41"), good.replace("O_CREAT", "O_MADE_UP"), ""):
        assert constant_problems([bad], headers), bad
    info = "pub struct AddrInfo {\n    pub ai_flags: c_int,\n    pub ai_addr: *mut c_void,\n}\n"
    assert struct_problems(info, [info], ["AddrInfo"]) == []
    assert struct_problems(info, [info.replace("c_int", "usize")], ["AddrInfo"])
    assert struct_problems("", [info], ["AddrInfo"])
    print("check_os self-test passed")


def main(argv):
    if argv == ["--self-test"]:
        self_test()
        return
    sources = library_sources()
    if argv == ["--write"]:
        with open(HEADER, "w") as f:
            f.write(header(sources))
        return
    if argv:
        sys.exit(__doc__)
    bad = declaration_problems(open(FFI).read(), sources, open(SYMBOLS).read())
    if not os.path.isfile(HEADER) or open(HEADER).read() != header(sources):
        bad.append("libc/include/os.h is not what the library's definitions give: scripts/check_os.py --write")
    bad += closure_problems(*tree())
    bad += list_problems(open(REFERENCE).read(), programs_of("init"))
    # (DL8 8E: a tool of the system set may speak a protocol, so it is listed with its reason too)
    bad += list_problems(open(REFERENCE).read(), programs_of("systools"), TOOLS_HEADING, "systools")
    os_sources = [open(p).read() for p in sorted(glob.glob(os.path.join(ROOT, "os", "src", "*.rs")))]
    headers = [open(p).read() for p in glob.glob(os.path.join(ROOT, "libc", "include", "**", "*.h"), recursive=True)]
    bad += constant_problems(os_sources, headers)
    bad += struct_problems(open(FFI).read(), sources)
    if bad:
        sys.exit("check_os: " + "\n  ".join([f"{len(bad)} problems"] + bad))
    print(f"check_os: {len(declared(open(FFI).read()))} declarations match the library; apps/ reaches no protocol; init/ has only the listed programs")


if __name__ == "__main__":
    main(sys.argv[1:])
