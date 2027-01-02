#!/usr/bin/env python3
"""The `os` crate and the programs on it against `libos.so` (DL6). No build and no compiler:

* every export `os/src/ffi.rs` declares is listed in `libos/symbols.txt` at `LIBOS_1`, and its signature is the one the library defines (by shape:
  every pointer is a pointer, every integer has its width);
* `libc/include/os.h` is as `--write` writes it from the library's `os_*` definitions (and the start);
* the programs under `apps/` depend on `os` alone and name none of `rt`, `proto`, `svc` or `oslibc`, and `os` takes `rt` and `oslibc` only for a
  static link.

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
CONSTANT = re.compile(r"^const ((?:O|SEEK|AF|SOCK|EAI|F|E)_?\w*):\s*\w+\s*=\s*(-?\w+);", re.M)
DEFINE = re.compile(r"^#define\s+(\w+)\s+\(?(-?(?:0x[0-9A-Fa-f]+|\d+))\)?\s*$", re.M)


def number(text):
    text = text.replace("_", "")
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


def struct_problems(ffi, sources):
    theirs = next((f for f in (fields(t, "AddrInfo") for t in sources) if f), None)
    mine = fields(ffi, "AddrInfo")
    return [] if mine and mine == theirs else [f"os's AddrInfo is {mine}, the library's {theirs}"]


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


def closure_problems(manifests, sources):
    """`manifests`: {path: Cargo.toml text}, `sources`: {path: a program's source}."""
    bad = []
    for path, text in manifests.items():
        deps = {}
        table = None
        for line in text.splitlines():
            line = line.strip()
            if line.startswith("["):
                table = line
            elif table and "dependencies" in table and "=" in line and not line.startswith("#"):
                deps[line.split("=")[0].strip().split(".")[0]] = line
        if path.startswith("apps"):
            bad += [f"{path}: depends on {d}, not on `os` alone" for d in deps if d != "os"]
        else:
            bad += [f"{path}: {d} is not optional (a dynamic program's closure is `os` and `falloc`)" for d, l in deps.items() if d != "falloc" and "optional = true" not in l]
    for path, text in sources.items():
        code = re.sub(r"//[^\n]*", "", text)
        for m in re.finditer(r"\b(rt|proto|svc|oslibc)\s*::|extern\s+crate\s+(rt|proto|svc|oslibc)\b|\buse\s+(rt|proto|svc|oslibc)\b", code):
            bad.append(f"{path}: names {m.group(1) or m.group(2) or m.group(3)}")
    if not sources:
        bad.append("apps/ has no source: nothing was read")
    return bad


def tree():
    rel = lambda p: os.path.relpath(p, ROOT)
    manifests = {rel(p): open(p).read() for p in (os.path.join(ROOT, "apps", "Cargo.toml"), os.path.join(ROOT, "os", "Cargo.toml"))}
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
    ok = {"apps/Cargo.toml": '[dependencies]\nos = { path = "../os" }\n', "os/Cargo.toml": '[dependencies]\nfalloc = {}\nrt = { optional = true }\n'}
    src = {"apps/src/a.rs": "use os::Args; // rt::x in a comment\n"}
    assert closure_problems(ok, src) == [], closure_problems(ok, src)
    for manifests, sources in (
        ({**ok, "apps/Cargo.toml": '[dependencies]\nos = {}\nrt = {}\n'}, src),
        ({**ok, "os/Cargo.toml": '[dependencies]\nrt = {}\n'}, src),
        (ok, {"apps/src/a.rs": "fn f() { rt::sys::exit(0) }"}),
        (ok, {"apps/src/a.rs": "use proto;"}),
        (ok, {}),
    ):
        assert closure_problems(manifests, sources), (manifests, sources)
    headers = ["#define O_CREAT 0x40\n#define EAI_AGAIN (-3)\n#define O_CLOEXEC 02000000\n"]
    good = "const O_CREAT: c_int = 0x40;\nconst EAI_AGAIN: c_int = -3;\nconst O_CLOEXEC: c_int = 0o2000000;\n"
    assert constant_problems([good], headers) == [], constant_problems([good], headers)
    for bad in (good.replace("0x40", "0x41"), good.replace("O_CREAT", "O_MADE_UP"), ""):
        assert constant_problems([bad], headers), bad
    info = "pub struct AddrInfo {\n    pub ai_flags: c_int,\n    pub ai_addr: *mut c_void,\n}\n"
    assert struct_problems(info, [info]) == []
    assert struct_problems(info, [info.replace("c_int", "usize")])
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
    os_sources = [open(p).read() for p in sorted(glob.glob(os.path.join(ROOT, "os", "src", "*.rs")))]
    headers = [open(p).read() for p in glob.glob(os.path.join(ROOT, "libc", "include", "**", "*.h"), recursive=True)]
    bad += constant_problems(os_sources, headers)
    bad += struct_problems(open(FFI).read(), sources)
    if bad:
        sys.exit("check_os: " + "\n  ".join([f"{len(bad)} problems"] + bad))
    print(f"check_os: {len(declared(open(FFI).read()))} declarations match the library; apps/ depends on os alone")


if __name__ == "__main__":
    main(sys.argv[1:])
