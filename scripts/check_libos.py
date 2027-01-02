#!/usr/bin/env python3
"""Check of the built `libos.so` (DL6). It must be:

  * a static-PIE shared object as every program is (`check_pie.py`: no PT_INTERP, RELRO, `-z now`, no text relocation), named `libos.so`, needing nothing;
  * exporting exactly what `libos/symbols.txt` lists, each at its version node (`name@NODE`): a removed, added or moved export fails, and so does a
    Rust-ABI (mangled) one; every export is a function or an object with a size (a program may take its address);
  * built from an archive whose C names are all accounted for (`--surface`): the version script is made from the list, so the built library cannot show a
    name the list lost. Every global name of default visibility that `rt`'s and the C library's objects define is in `libos/symbols.txt` (exported) or in
    `libos/local.txt` (kept local on purpose);
  * relocated by `R_RISCV_RELATIVE` alone (it binds its own symbols, so the spawner relocates it as any static-PIE);
  * without `PT_TLS`, with the kernel ABI note (`.note.sysabi`, AC1b);
  * inside its budget of private pages: the pages of its writable segments (RELRO, data, bss), which every process that runs it pays (`libos/budget.txt`, a figure for each build profile; a rise needs its line
    changed in the same pull request, with the reason).

  * keeping every released export: each line of `released.txt` beside the symbol list is still in it (the list only grows).

Usage: check_libos.py LIBOS_SO SYMBOLS BUDGET PROFILE | --surface SYMTABS SYMBOLS LOCAL | --self-test. SYMTABS is `llvm-readobj --elf-output-style=GNU
--symbols` of the archive. Prints the file size, the text pages and the private pages."""
import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import check_pie  # noqa: E402

PAGE = 4096
PT_LOAD, PT_DYNAMIC, PT_NOTE, PT_TLS = 1, 2, 4, 7
PF_X, PF_W = 1, 2
SHT_DYNSYM, SHT_VERDEF, SHT_VERSYM = 11, 0x6FFFFFFD, 0x6FFFFFFF
DT_NULL, DT_NEEDED, DT_STRTAB, DT_RELA, DT_RELASZ, DT_SONAME, DT_REL, DT_JMPREL = 0, 1, 5, 7, 8, 14, 17, 23
# constructors and destructors: nothing runs the library's own, and `kshared::elf` refuses the tags
DT_RUN = {12: "DT_INIT", 13: "DT_FINI", 25: "DT_INIT_ARRAY", 26: "DT_FINI_ARRAY", 32: "DT_PREINIT_ARRAY"}
STT_OBJECT, STT_FUNC = 1, 2
# the members of the archive whose names are the library's surface
OWN_CRATES = ("oslibc-", "rt-", "rtcore-")
# (DL8) the crate that defines the system surface: every `@LIBOS_SYSTEM` name and no other. It does not depend on the C library, so no name of the surface can
# reach it.
CORE_CRATE = "rtcore-"
R_RISCV_RELATIVE = 3
NOTE_OWNER, NOTE_TYPE = b"SYSABI\0", 1


def cstr(data, at):
    return data[at : data.index(b"\0", at)].decode()


def sections(data):
    """(type, offset, size, link) of every section."""
    shoff = struct.unpack_from("<Q", data, 40)[0]
    shentsize, shnum = struct.unpack_from("<HH", data, 58)
    out = []
    for i in range(shnum):
        _name, t, _flags, _addr, off, size, link = struct.unpack_from("<IIQQQQI", data, shoff + i * shentsize)
        out.append((t, off, size, link))
    return out


def version_names(data, secs):
    """{version index: node name} of the version definitions, the base definition (the file's own name) left out."""
    out = {}
    for t, off, size, link in secs:
        if t != SHT_VERDEF:
            continue
        strings = secs[link][1]
        at = off
        while at < off + size:
            _ver, flags, ndx, _cnt, _hash, aux, nxt = struct.unpack_from("<HHHHIII", data, at)
            if not flags & 1:
                out[ndx] = cstr(data, strings + struct.unpack_from("<I", data, at + aux)[0])
            if not nxt:
                break
            at += nxt
    return out


def dynamic_symbols(data):
    """(exports, imports, untyped): the defined symbols of `.dynsym` that another object could bind to, as (name, node or ""), the names of the undefined
    ones, and of the exports that are neither a function nor an object with a size."""
    secs = sections(data)
    names = version_names(data, secs)
    versym = next((off for t, off, _s, _l in secs if t == SHT_VERSYM), None)
    exports, imports, untyped = [], [], []
    for t, off, size, link in secs:
        if t != SHT_DYNSYM:
            continue
        strings = secs[link][1]
        for i in range(1, size // 24):
            name_at, info, other, shndx, _value, sym_size = struct.unpack_from("<IBBHQQ", data, off + i * 24)
            name = cstr(data, strings + name_at)
            if shndx == 0:
                imports.append(name)
            elif info >> 4 != 0 and other & 3 in (0, 3):
                # (a hidden version, the high bit, is no default definition: a new reference does not bind to it, so it is not the listed export)
                version = 0 if versym is None else struct.unpack_from("<H", data, versym + i * 2)[0]
                node = "(hidden version)" if version & 0x8000 else names.get(version, "")
                if not (shndx == 0xFFF1 and name in names.values()):  # (a node's own name, as some linkers define it)
                    exports.append((name, node))
                    if not (info & 15 == STT_FUNC or (info & 15 == STT_OBJECT and sym_size)):
                        untyped.append(name)
    return exports, imports, untyped


def listed(text):
    """The `name@NODE` lines of the symbol list."""
    return [l for l in (x.strip() for x in text.splitlines()) if l and not l.startswith("#")]


def released_problems(released, symbols):
    """The released exports the list no longer has at their node."""
    return [f"released and no longer listed (LIBOS_N only grows): {s}" for s in sorted(set(released) - set(symbols))]


def budget_of(text, profile):
    """The pages the budget file gives `profile`: its lines are `PROFILE PAGES` (and comments)."""
    found = [l.split()[1] for l in listed(text) if l.split()[0] == profile and len(l.split()) == 2]
    if len(found) != 1 or not found[0].isdigit():
        raise ValueError(f"the budget file has no one `{profile} PAGES` line")
    return int(found[0])


def pages(phs, flag):
    """The pages that the PT_LOAD segments with `flag` cover in memory."""
    seen = set()
    for t, flags, _off, vaddr, _filesz, memsz in phs:
        if t == PT_LOAD and flags & flag and memsz:
            seen.update(range(vaddr // PAGE, (vaddr + memsz + PAGE - 1) // PAGE))
    return len(seen)


def has_abi_note(data, phs):
    for t, _flags, off, _vaddr, filesz, _memsz in phs:
        at = off
        while t == PT_NOTE and at + 12 <= off + filesz:
            namesz, descsz, kind = struct.unpack_from("<III", data, at)
            if kind == NOTE_TYPE and data[at + 12 : at + 12 + namesz] == NOTE_OWNER:
                return True
            at += 12 + (namesz + 3) // 4 * 4 + (descsz + 3) // 4 * 4
    return False


def surface_of(symtabs, crates=OWN_CRATES):
    """The C names the library's own objects define for others: global or weak, of default visibility, not mangled."""
    names, own = set(), False
    for line in symtabs.splitlines():
        if line.startswith("File:"):
            own = line.split("(", 1)[-1].startswith(crates)
            continue
        f = line.split()
        if own and len(f) == 8 and f[4] in ("GLOBAL", "WEAK") and f[5] in ("DEFAULT", "PROTECTED") and f[6] != "UND":
            if not f[7].startswith(("_R", "_ZN")):
                names.add(f[7])
    return names


def surface_problems(symtabs, symbols, local):
    """Where the archive's C names and the two lists disagree."""
    built = surface_of(symtabs)
    if not built:
        return ["the archive's symbol tables name nothing: they were not read"]
    exported = {s.split("@")[0] for s in symbols}
    bad = [f"defined by the library and in neither list (symbols.txt to export it, local.txt to keep it): {n}" for n in sorted(built - exported - set(local))]
    bad += [f"in both symbols.txt and local.txt: {n}" for n in sorted(exported & set(local))]
    bad += [f"in local.txt and not defined by the library: {n}" for n in sorted(set(local) - built)]
    system = {s.split("@")[0] for s in symbols if s.endswith("@LIBOS_SYSTEM")}
    core = surface_of(symtabs, CORE_CRATE)
    bad += [f"at LIBOS_SYSTEM and not defined by the core crate (`rtcore`): {n}" for n in sorted(system - core)]
    bad += [f"defined by the core crate (`rtcore`) and not at LIBOS_SYSTEM: {n}" for n in sorted(core - system)]
    return bad


def problems_of(data, symbols, budget):
    """(list of problems, private pages, text pages) of a built library."""
    parsed = check_pie.parse(data)
    if parsed is None:
        return ["not an ELF file"], 0, 0
    _etype, phs = parsed
    bad, _stats = check_pie.problems_of(data)
    private, text = pages(phs, PF_W), pages(phs, PF_X)
    if any(p[0] == PT_TLS for p in phs):
        bad.append("PT_TLS: the library has thread-local storage of its own, which nothing sets up before it runs")
    if not has_abi_note(data, phs):
        bad.append("no kernel ABI note (.note.sysabi)")

    tags = []
    for t, _flags, off, _vaddr, filesz, _memsz in phs:
        if t == PT_DYNAMIC:
            for tag, val in struct.iter_unpack("<QQ", data[off : off + filesz]):
                if tag == DT_NULL:
                    break
                tags.append((tag, val))
    val = dict(tags)
    if any(tag == DT_NEEDED for tag, _ in tags):
        bad.append("DT_NEEDED: the library needs another object")
    soname = None
    if DT_SONAME in val and DT_STRTAB in val:
        where = check_pie.file_offset(phs, val[DT_STRTAB] + val[DT_SONAME], 1)
        soname = cstr(data, where[0]) if where else None
    if soname != "libos.so":
        bad.append(f"DT_SONAME is {soname!r}, not 'libos.so'")
    for tag in sorted(DT_RUN.keys() & val.keys()):
        bad.append(f"{DT_RUN[tag]}: the library has constructors or destructors, which nothing runs")
    if DT_REL in val or DT_JMPREL in val:
        bad.append("a DT_REL or DT_JMPREL table: symbolic relocations are left to the loader of the library")
    if val.get(DT_RELASZ, 0) and DT_RELA in val:
        where = check_pie.file_offset(phs, val[DT_RELA], val[DT_RELASZ])
        if where:
            for at, info, _add in struct.iter_unpack("<QQQ", data[where[0] : where[0] + val[DT_RELASZ]]):
                if info != R_RISCV_RELATIVE:
                    bad.append(f"relocation of type {info & 0xFFFFFFFF} against symbol {info >> 32} at {at:#x}: only relative relocations are allowed")
                    break

    exports, imports, untyped = dynamic_symbols(data)
    if untyped:
        bad.append(f"{len(untyped)} exports are neither a function nor a sized object (give the assembly `.type` and `.size`): {', '.join(sorted(untyped))}")
    if imports:
        bad.append(f"undefined symbols: {', '.join(sorted(imports)[:8])}")
    mangled = sorted(n for n, _ in exports if n.startswith(("_R", "_ZN")))
    if mangled:
        bad.append(f"{len(mangled)} Rust-ABI (mangled) symbols are exported, the first {mangled[0]}")
    built = {f"{n}@{v or '(no version)'}" for n, v in exports if not n.startswith(("_R", "_ZN"))}
    want = set(symbols)
    if len(want) != len(symbols) or len({s.split("@")[0] for s in want}) != len(want):
        bad.append("the symbol list names a symbol twice")
    for s in sorted(want - built):
        bad.append(f"listed and not exported: {s}")
    for s in sorted(built - want):
        bad.append(f"exported and not listed: {s}")

    if private > budget:
        bad.append(f"{private} private pages, over the budget of {budget} (libos/budget.txt: every process that runs the library pays them)")
    return bad, private, text


def image(exports=(("open", 2), ("__os_hook", 3)), rela=(), data_memsz=PAGE, tls=False, note=True, soname=b"libos.so", imports=(), info=0x12, init=False):
    """A small library for the self-test: one RX segment (headers, tables), one RW segment (the dynamic section, data)."""
    strings = bytearray(b"\0")

    def s(text):
        at = len(strings)
        strings.extend(text + b"\0")
        return at

    sym = bytearray(24)
    ver = bytearray(2)
    for name, node in exports:
        sym += struct.pack("<IBBHQQ", s(name.encode()), info, 0, 1, 0, 0)
        ver += struct.pack("<H", node)
    for name in imports:
        sym += struct.pack("<IBBHQQ", s(name.encode()), 0x10, 0, 0, 0, 0)
        ver += struct.pack("<H", 0)
    so = s(soname)
    nodes = [(1, 1, soname), (2, 0, b"LIBOS_1"), (3, 0, b"LIBOS_PRIVATE")]
    verdef = bytearray()
    for i, (ndx, flags, name) in enumerate(nodes):
        verdef += struct.pack("<HHHHIII", 1, flags, ndx, 1, 0, 20, 28 if i + 1 < len(nodes) else 0) + struct.pack("<II", s(name), 0)
    abi_note = struct.pack("<III", 7, 8, 1) + b"SYSABI\0\0" + bytes(8)

    d = bytearray(0x3000)
    at = {}
    pos = 0x400
    for key, blob in (("str", strings), ("sym", sym), ("ver", ver), ("verdef", verdef), ("note", abi_note), ("rela", b"".join(struct.pack("<QQQ", *r) for r in rela))):
        at[key] = (pos, len(blob))
        d[pos : pos + len(blob)] = blob
        pos = (pos + len(blob) + 15) & ~7
    assert pos < 0x1000, "the self-test image's tables outgrew its first page"
    dyn = [(DT_STRTAB, at["str"][0]), (DT_SONAME, so), (check_pie.DT_FLAGS, check_pie.DF_BIND_NOW)]
    if rela:
        dyn += [(DT_RELA, at["rela"][0]), (DT_RELASZ, at["rela"][1])]
    if init:
        dyn.append((25, 0x2200))
    dyn.append((DT_NULL, 0))
    for i, e in enumerate(dyn):
        struct.pack_into("<QQ", d, 0x2000 + i * 16, *e)

    phdr = lambda t, f, o, fs, ms: struct.pack("<IIQQQQQQ", t, f, o, o, o, fs, ms, PAGE)
    phs = [
        phdr(PT_LOAD, 5, 0, 0x1000, 0x1000),
        phdr(PT_LOAD, 6, 0x2000, 0x400, data_memsz),
        phdr(PT_DYNAMIC, 6, 0x2000, len(dyn) * 16, len(dyn) * 16),
        phdr(check_pie.PT_GNU_RELRO, 4, 0x2000, 0x100, 0x100),
    ]
    if note:
        phs.append(phdr(PT_NOTE, 4, at["note"][0], at["note"][1], at["note"][1]))
    if tls:
        phs.append(phdr(PT_TLS, 4, 0x2200, 8, 8))
    d[:4] = b"\x7fELF"
    struct.pack_into("<H", d, 16, 3)
    struct.pack_into("<Q", d, 32, 64)
    struct.pack_into("<HH", d, 54, 56, len(phs))
    for i, ph in enumerate(phs):
        d[64 + i * 56 : 64 + (i + 1) * 56] = ph
    secs = [(0, 0, 0, 0), (3, *at["str"], 0), (SHT_DYNSYM, *at["sym"], 1), (SHT_VERSYM, *at["ver"], 2), (SHT_VERDEF, *at["verdef"], 1)]
    struct.pack_into("<Q", d, 40, 0x2800)
    struct.pack_into("<HH", d, 58, 64, len(secs))
    for i, (t, off, size, link) in enumerate(secs):
        struct.pack_into("<IIQQQQI", d, 0x2800 + i * 64, 0, t, 0, 0, off, size, link)
    return bytes(d)


def self_test():
    symbols = ["open@LIBOS_1", "__os_hook@LIBOS_PRIVATE"]

    def check(budget=1, **kw):
        return problems_of(image(**kw), symbols, budget)[0]

    def refuses(word, **kw):
        bad = check(**kw)
        assert any(word in m for m in bad), f"{kw}: wanted {word!r}, got {bad}"

    assert check() == [], check()
    assert check(rela=[(0x2300, R_RISCV_RELATIVE, 0)]) == []
    # the four of the plan: a removed export, a Rust-ABI export, a symbolic relocation, one page over the budget
    refuses("listed and not exported: open@LIBOS_1", exports=(("__os_hook", 3),))
    refuses("Rust-ABI", exports=(("open", 2), ("__os_hook", 3), ("_RNvC2rt4heap", 2)))
    refuses("only relative relocations", rela=[(0x2300, (1 << 32) | 2, 0)])
    refuses("over the budget", data_memsz=PAGE + 1)
    assert check(data_memsz=PAGE + 1, budget=2) == []
    # and the rest
    refuses("exported and not listed: extra@LIBOS_1", exports=(("open", 2), ("__os_hook", 3), ("extra", 2)))
    refuses("exported and not listed: open@LIBOS_PRIVATE", exports=(("open", 3), ("__os_hook", 3)))
    refuses("exported and not listed: open@(no version)", exports=(("open", 1), ("__os_hook", 3)))
    refuses("undefined symbols: main", imports=("main",))
    refuses("PT_TLS", tls=True)
    refuses("ABI note", note=False)
    refuses("DT_SONAME", soname=b"other.so")
    refuses("neither a function", info=0x10)  # (NOTYPE: an assembly label without `.type`)
    refuses("neither a function", info=0x11)  # (an object with no size)
    refuses("DT_INIT_ARRAY", init=True)
    refuses("(hidden version)", exports=(("open", 0x8002), ("__os_hook", 3)))
    row = "     1: 0000000000000000     0 FUNC    {} {}    3 {}"
    tables = "\n".join(
        ["File: a.a(oslibc-1.oslibc.o)", row.format("GLOBAL", "DEFAULT", "open"), row.format("GLOBAL", "DEFAULT", "strlen"), row.format("GLOBAL", "HIDDEN ", "anon"),
         row.format("GLOBAL", "DEFAULT", "_RNvC2rt4heap"), "File: a.a(compiler_builtins-1.o)", row.format("GLOBAL", "DEFAULT", "__udivti3")]
    )
    assert surface_problems(tables, ["open@LIBOS_1"], ["strlen"]) == [], surface_problems(tables, ["open@LIBOS_1"], ["strlen"])
    for symbols_, local, word in ((["open@LIBOS_1"], [], "neither list"), ([], ["strlen"], "neither list"), (["open@LIBOS_1"], ["open", "strlen"], "in both"),
                                  (["open@LIBOS_1"], ["strlen", "gone"], "not defined")):
        assert any(word in m for m in surface_problems(tables, symbols_, local)), (symbols_, local, word)
    assert surface_problems("", [], []), "nothing read is a failure"
    # DL8: the system surface is the core crate's
    entry = lambda crate, name: f"File: liblibos.a({crate}-1.{crate}.2.rcgu.o)\n    1: 0000000000000000     8 FUNC    GLOBAL DEFAULT     2 {name}\n"
    held = entry("rtcore", "__libos_sys_alloc") + entry("oslibc", "open")
    listed_ = ["__libos_sys_alloc@LIBOS_SYSTEM", "open@LIBOS_1"]
    assert surface_problems(held, listed_, []) == [], surface_problems(held, listed_, [])
    assert any("not defined by the core" in m for m in surface_problems(entry("oslibc", "__libos_sys_alloc") + entry("oslibc", "open"), listed_, []))
    assert any("and not at LIBOS_SYSTEM" in m for m in surface_problems(held + entry("rtcore", "stray"), listed_, ["stray"]))
    assert released_problems(["open@LIBOS_1"], symbols) == []
    for gone in ("gone@LIBOS_1", "__os_hook@LIBOS_1"):
        assert released_problems([gone], symbols), gone
    assert listed("  # indented\n") == []
    assert listed("# c\n\n a@LIBOS_1 \n") == ["a@LIBOS_1"]
    assert budget_of("# pages\ndebug 12\nrelease 7\n", "release") == 7
    print("check_libos self-test passed")


def main(argv):
    if argv == ["--self-test"]:
        self_test()
        return
    if len(argv) == 4 and argv[0] == "--surface":
        texts = [open(p).read() for p in argv[1:]]
        bad = surface_problems(texts[0], listed(texts[1]), listed(texts[2]))
        if bad:
            shown = "\n  ".join(bad[:80])
            sys.exit(f"check_libos: {len(bad)} problems with the names the library defines\n  {shown}")
        print(f"check_libos: {len(surface_of(texts[0]))} names defined by the library's own objects, each exported or listed as local")
        return
    if len(argv) != 4:
        sys.exit(__doc__)
    so, symbols, budget_file, profile = argv
    if not os.path.isfile(so):
        sys.exit(f"check_libos: {so} does not exist")
    with open(so, "rb") as f:
        data = f.read()
    with open(symbols) as f:
        names = listed(f.read())
    with open(budget_file) as f:
        budget = budget_of(f.read(), profile)
    bad, private, text = problems_of(data, names, budget)
    with open(os.path.join(os.path.dirname(symbols), "released.txt")) as f:
        bad += released_problems(listed(f.read()), names)
    if bad:
        shown = "\n  ".join(bad[:40])
        sys.exit(f"check_libos: {so}: {len(bad)} problems\n  {shown}")
    print(f"check_libos: {so}: {len(names)} exports, {len(data)} bytes, {text} text pages, {private} private pages (budget {budget})")


if __name__ == "__main__":
    main(sys.argv[1:])
