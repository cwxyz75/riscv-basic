#!/usr/bin/env python3
"""Build check of every user program in a directory (HD2, DL2): each is position-independent (`e_type` ET_DYN: a static-PIE, a shared object or a dynamic program) linked with `-z relro -z now -z text`:

  * a PT_GNU_RELRO that lies inside one writable PT_LOAD, and `DT_FLAGS` with BIND_NOW;
  * no `DT_TEXTREL` and no `DF_TEXTREL`, and no relocation (RELA or packed RELR) on a word outside the file bytes of a writable PT_LOAD: nothing
    relocates read-only memory (the link would have failed, and `kcore::elf` refuses such an image).

**A dynamic program** (DL1: it has a `PT_INTERP`) names `libos.so`, needs it, needs a `LIBOS_*` version of it and no other, and is held to the rules above. No
file anywhere has a copy relocation.

**Which programs are dynamic** (DL8): with `--linkage`, every program of the directory is, but for the ones `scripts/static_programs.txt` lists with a
reason, and those are static; a listed program that is not there is a problem too.

Usage: check_pie.py DIR [--stats | --fixtures | --linkage] | --self-test. `--fixtures` reports each dynamic fixture's interpreter, needed list and version needs, and
fails unless all are there as `FIXTURES` says. `--stats` prints, for each program, the size of the packed table and what the same relocations take as RELA."""
import os
import struct
import sys
import tempfile

PROGRAMS_SKIP = {"build", "deps", "examples", "incremental"}
PT_LOAD, PT_DYNAMIC, PT_INTERP, PT_GNU_RELRO = 1, 2, 3, 0x6474E552
PF_W = 2
DT_SYMTAB = 6
DT_NULL, DT_RELA, DT_RELASZ, DT_TEXTREL, DT_FLAGS = 0, 7, 8, 22, 30
DT_RELRSZ, DT_RELR = 35, 36
DT_NEEDED, DT_PLTRELSZ, DT_STRTAB, DT_STRSZ, DT_JMPREL = 1, 2, 5, 10, 23
DT_VERNEED, DT_VERNEEDNUM = 0x6FFFFFFE, 0x6FFFFFFF
DT_INIT, DT_FINI, DT_SONAME, DT_REL, DT_INIT_ARRAY, DT_FINI_ARRAY, DT_GNU_HASH = 12, 13, 14, 17, 25, 26, 0x6FFFFEF5
DT_PREINIT_ARRAY = 32
PT_TLS = 7
R_RISCV_COPY = 4
# the one interpreter there is (DL1): a bare name, asked of the starter's own source
INTERPRETER = b"libos.so\0"
DF_TEXTREL, DF_BIND_NOW = 4, 8


def parse(data):
    """(etype, phdrs) of an ELF64 file, or None if it is not one. A phdr is (type, flags, offset, vaddr, filesz, memsz)."""
    if data[:4] != b"\x7fELF":
        return None
    etype = struct.unpack_from("<H", data, 16)[0]
    phoff = struct.unpack_from("<Q", data, 32)[0]
    phentsize, phnum = struct.unpack_from("<HH", data, 54)
    phs = []
    for i in range(phnum):
        t, flags, off, vaddr, _paddr, filesz, memsz, _al = struct.unpack_from("<IIQQQQQQ", data, phoff + i * phentsize)
        phs.append((t, flags, off, vaddr, filesz, memsz))
    return etype, phs


def file_offset(phs, vaddr, size):
    """The file offset of [vaddr, vaddr+size) if it lies in the file bytes of a PT_LOAD, with that segment's flags; else None."""
    for t, flags, off, va, filesz, _memsz in phs:
        if t == PT_LOAD and va <= vaddr and vaddr + size <= va + filesz:
            return off + (vaddr - va), flags
    return None


def relr_words(table):
    """The word addresses a packed table names (the standard decoding: an address entry, then bitmaps of the 63 words after it)."""
    out, nxt = [], 0
    for (e,) in struct.iter_unpack("<Q", table):
        if e & 1 == 0:
            out.append(e)
            nxt = e + 8
        else:
            bits, w = e >> 1, nxt
            while bits:
                if bits & 1:
                    out.append(w)
                bits >>= 1
                w += 8
            nxt += 63 * 8
    return out


def problems_of(data):
    """(list of problems, (relr bytes, rela bytes, count of relative relocations)) of one program."""
    etype, phs = parse(data)
    bad = []
    interp = [p for p in phs if p[0] == PT_INTERP]
    if etype != 3:
        return [f"e_type {etype}{' with PT_INTERP' if interp else ''}, not a static-PIE"], (0, 0, 0)
    if interp:
        off, filesz = interp[0][2], interp[0][4]
        if len(interp) != 1 or data[off : off + filesz] != INTERPRETER:
            bad.append(f"its interpreter is {data[off : off + filesz]!r}, not {INTERPRETER!r}")
    relro = [p for p in phs if p[0] == PT_GNU_RELRO]
    if len(relro) != 1:
        bad.append(f"{len(relro)} PT_GNU_RELRO headers (want 1: link with -z relro)")
    else:
        _, _, _, va, _, memsz = relro[0]
        if not any(p[0] == PT_LOAD and p[1] & PF_W and p[3] <= va and va + memsz <= p[3] + p[5] for p in phs):
            bad.append("PT_GNU_RELRO is not inside a writable PT_LOAD")
    dyn = [p for p in phs if p[0] == PT_DYNAMIC]
    tags, needed = {}, []
    if len(dyn) == 1:
        _, _, off, _, filesz, _ = dyn[0]
        for tag, val in struct.iter_unpack("<QQ", data[off : off + filesz]):
            if tag == DT_NULL:
                break
            if tag == DT_NEEDED:
                needed.append(val)
            tags[tag] = val
    flags = tags.get(DT_FLAGS, 0)
    if not flags & DF_BIND_NOW:
        bad.append("no DF_BIND_NOW (link with -z now)")
    if DT_TEXTREL in tags or flags & DF_TEXTREL:
        bad.append("DT_TEXTREL: the link relocates read-only memory (link with -z text)")
    words, relr_n, rela_n = [], 0, 0
    if tags.get(DT_RELRSZ, 0) and DT_RELR in tags:
        where = file_offset(phs, tags[DT_RELR], tags[DT_RELRSZ])
        if where is None:
            bad.append("the packed table is outside the file bytes of every segment")
        else:
            words += relr_words(data[where[0] : where[0] + tags[DT_RELRSZ]])
            relr_n = tags[DT_RELRSZ]
    for table, size in ((DT_RELA, DT_RELASZ), (DT_JMPREL, DT_PLTRELSZ)):
        if not tags.get(size, 0) or table not in tags:
            continue
        where = file_offset(phs, tags[table], tags[size])
        if where is None:
            bad.append("the relocation table is outside the file bytes of every segment")
            continue
        for off, info, _add in struct.iter_unpack("<QQQ", data[where[0] : where[0] + tags[size]]):
            words.append(off)
            # (the library binds its own symbols, `-Bsymbolic`: a copy would split a variable such as `environ` in two; link with `-z nocopyreloc`)
            if info & 0xFFFFFFFF == R_RISCV_COPY:
                bad.append(f"a copy relocation of the word at {off:#x}")
        rela_n += tags[size]
    if interp:
        bad += dynamic_problems(data, phs, tags, needed)
    for w in words:
        where = file_offset(phs, w, 8)
        if where is None or not where[1] & PF_W:
            bad.append(f"relocation of the word at {w:#x}, which is not in a writable segment (-z text)")
            break
    return bad, (relr_n, rela_n, len(words))


def string_at(data, phs, tags, off):
    """The string at `off` of the dynamic string table, or empty."""
    where = file_offset(phs, tags.get(DT_STRTAB, 0), tags.get(DT_STRSZ, 0))
    if where is None or off >= tags.get(DT_STRSZ, 0):
        return b""
    start = where[0] + off
    return data[start : data.index(0, start)]


def version_needs(data, phs, tags):
    """The versions needed of `libos.so`, or None when the table is not where the file has bytes."""
    versions = []
    at = tags.get(DT_VERNEED)
    for _ in range(tags.get(DT_VERNEEDNUM, 0)):
        where = None if at is None else file_offset(phs, at, 16)
        if where is None:
            return None
        _, count, file, aux, nxt = struct.unpack_from("<HHIII", data, where[0])
        vat = at + aux
        for _ in range(count):
            w = file_offset(phs, vat, 16)
            if w is None:
                return None
            _, _, _, name, vnext = struct.unpack_from("<IHHII", data, w[0])
            if string_at(data, phs, tags, file) == b"libos.so":
                versions.append(string_at(data, phs, tags, name))
            vat += vnext
        at += nxt
    return versions


def dynamic_problems(data, phs, tags, needed):
    """What a dynamic program needs besides (DL1): `libos.so` among its DT_NEEDED, and a `LIBOS_*` version of it, which is its ABI check (it carries no kernel
    ABI note), and no version of the library that is not one."""
    names = [string_at(data, phs, tags, n) for n in needed]
    if b"libos.so" not in names:
        return [f"a dynamic program that needs libos.so does not name it in DT_NEEDED ({names})"]
    versions = version_needs(data, phs, tags)
    if versions is None:
        return ["the version needs are outside the file bytes of every segment"]
    if not versions or any(not v.startswith(b"LIBOS_") for v in versions):
        return [f"the version needs of libos.so are {versions}, want LIBOS_* only and at least one"]
    return []


# the programs that test the library, which alone may bind its test hooks (`LIBOS_PRIVATE` is no interface: docs/reference/LIBOS-ABI.md)
TEST_PROGRAMS = ("ctest", "suite", "dyntest", "dltest")


def private_problems(name, data):
    """A module that is no test of the library and needs `LIBOS_PRIVATE` of it."""
    parsed = parse(data)
    tags = dynamic_tags(data, parsed[1])[0] if parsed else {}
    if name in TEST_PROGRAMS or b"LIBOS_PRIVATE" not in (version_needs(data, parsed[1], tags) or []):
        return []
    return ["it needs LIBOS_PRIVATE of libos.so, the library's test hooks"]


def dynamic_tags(data, phs):
    """(the dynamic section's tags, the DT_NEEDED string offsets in order)."""
    tags, needed = {}, []
    for p in phs:
        if p[0] == PT_DYNAMIC:
            for tag, val in struct.iter_unpack("<QQ", data[p[2] : p[2] + p[4]]):
                if tag == DT_NULL:
                    break
                if tag == DT_NEEDED:
                    needed.append(val)
                tags[tag] = val
    return tags, needed


# DL8: the system set's dynamic programs: every daemon (`daemons/src/bin/`; `init` is `sysinit/`'s, and static) and the tools of `systools/src/bin/`
# (`scripts/check_os.py` holds those to their list). Each links `rt` and `proto` statically and takes the process's singletons from `libos.so`'s system
# surface (`LIBOS_SYSTEM`, version-locked to the boot image, no interface). A daemon and `sh` never enter the C library, which holds no state for them;
# the tools of `C_START` start as C programs do, and use it for their standard streams.
def _bins(package):
    at = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), package, "src", "bin")
    return [f[:-3] for f in os.listdir(at) if f.endswith(".rs")]


C_START = ("netinfo", "ping")
SYSTEM_PROGRAMS = tuple(sorted(_bins("daemons") + _bins("systools")))
# what the compiler itself emits calls of, which `libos.so` exports at `LIBOS_1` as every C library does
MEM_NAMES = (b"memcpy", b"memmove", b"memset", b"memcmp", b"bcmp")
SHT_DYNSYM, SHT_VERNEED, SHT_VERSYM = 11, 0x6FFFFFFE, 0x6FFFFFFF


def undefined_symbols(data):
    """(name, version node or b"") of every undefined symbol of `.dynsym`, by the section headers, or None where there is no `.dynsym`."""
    shoff = struct.unpack_from("<Q", data, 40)[0]
    shentsize, shnum = struct.unpack_from("<HH", data, 58)
    secs = [struct.unpack_from("<IIQQQQI", data, shoff + i * shentsize)[1:] for i in range(shnum)]
    of = {t: (off, size, link) for t, _flags, _addr, off, size, link in secs}
    if SHT_DYNSYM not in of:
        return None
    off, size, link = of[SHT_DYNSYM]
    strings = secs[link][3]
    string = lambda at: data[strings + at : data.index(0, strings + at)]
    names = {}
    if SHT_VERNEED in of:
        at, _size, _link = of[SHT_VERNEED]
        while True:
            _ver, count, _file, aux, nxt = struct.unpack_from("<HHIII", data, at)
            vat = at + aux
            for _ in range(count):
                _hash, _flags, ndx, name, vnext = struct.unpack_from("<IHHII", data, vat)
                names[ndx & 0x7FFF] = string(name)
                vat += vnext
            if not nxt:
                break
            at += nxt
    versym = of.get(SHT_VERSYM)
    out = []
    for i in range(1, size // 24):
        name, _info, _other, shndx = struct.unpack_from("<IBBH", data, off + i * 24)
        if shndx == 0:
            version = struct.unpack_from("<H", data, versym[0] + i * 2)[0] & 0x7FFF if versym else 0
            out.append((string(name), names.get(version, b"")))
    return out


def system_problems(name, data):
    """A program of the system set (`SYSTEM_PROGRAMS`) that is not a dynamic program needing `libos.so` alone and binding `LIBOS_SYSTEM` alone (`mem*` apart),
    or that has constructors or destructors, which only the C start runs and it has none. One of `C_START` may bind `LIBOS_1` too and have them. Any other
    module that binds `LIBOS_SYSTEM`."""
    parsed = parse(data)
    if name not in SYSTEM_PROGRAMS:
        tags = dynamic_tags(data, parsed[1])[0] if parsed else {}
        if parsed and b"LIBOS_SYSTEM" in (version_needs(data, parsed[1], tags) or []):
            return ["it needs LIBOS_SYSTEM of libos.so, which is for the dynamic programs of the system set alone"]
        return []
    if not any(p[0] == PT_INTERP for p in parsed[1]):
        return ["a program of the system set that is not dynamic (no PT_INTERP)"]
    tags, needed = dynamic_tags(data, parsed[1])
    needed = [string_at(data, parsed[1], tags, n) for n in needed]
    bad = [] if needed == [b"libos.so"] else [f"a program of the system set needs {needed}, not libos.so alone"]
    c_start = name in C_START
    for tag, what in ((DT_INIT_ARRAY, "DT_INIT_ARRAY"), (DT_FINI_ARRAY, "DT_FINI_ARRAY"), (DT_PREINIT_ARRAY, "DT_PREINIT_ARRAY")):
        if tag in tags and not c_start:
            bad.append(f"{what}, which nothing runs in a program of the system set (it does not call the C start)")
    symbols = undefined_symbols(data)
    if symbols is None:
        return bad + ["no .dynsym to read its imports from"]
    for symbol, node in symbols:
        if node != b"LIBOS_SYSTEM" and not ((symbol in MEM_NAMES or c_start) and node == b"LIBOS_1"):
            bad.append(f"it binds {symbol.decode()}@{node.decode() or '(no version)'}: a program of the system set binds LIBOS_SYSTEM (and mem*) alone")
    return bad


def problems(d, stats=False):
    bad, n = [], 0
    for name in sorted(os.listdir(d)):
        p = os.path.join(d, name)
        if name in PROGRAMS_SKIP or name.endswith(".d") or not os.path.isfile(p):
            continue
        data = open(p, "rb").read()
        if parse(data) is None:
            continue
        n += 1
        b, (relr, rela, count) = problems_of(data)
        bad += [f"{name}: {m}" for m in b + private_problems(name, data) + system_problems(name, data)]
        if stats:
            print(f"{name}: {count} relocations, packed table {relr} bytes, RELA table {rela} bytes (as RELA they would take {24 * count})")
    return n, bad


STATIC_LIST = os.path.join(os.path.dirname(os.path.abspath(__file__)), "static_programs.txt")


def static_list(text):
    """{name: reason} of `static_programs.txt`, and its problems."""
    out, bad = {}, []
    for line in text.split("\n"):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        name, _, why = line.partition(":")
        if not why.strip():
            bad.append(f"static_programs.txt gives no reason for {name}")
        if name in out:
            bad.append(f"static_programs.txt lists {name} twice")
        out[name] = why.strip()
    return out, bad


def linkage_problems(programs, listed):
    """`programs`: {name: its bytes} (no shared objects), `listed`: the names that are static."""
    bad = []
    for name, data in sorted(programs.items()):
        dynamic = any(p[0] == PT_INTERP for p in parse(data)[1])
        if dynamic and name in listed:
            bad.append(f"{name}: dynamic, and static_programs.txt lists it")
        if not dynamic and name not in listed:
            bad.append(f"{name}: static, and static_programs.txt does not list it (a program links libos.so dynamically)")
    bad += [f"static_programs.txt lists {name}, which the build does not have" for name in sorted(set(listed) - set(programs))]
    return bad


def programs_of(d):
    """{name: bytes} of the ELF programs in `d` (shared objects are none)."""
    out = {}
    for name in sorted(os.listdir(d)):
        p = os.path.join(d, name)
        if name in PROGRAMS_SKIP or name.endswith((".d", ".so")) or not os.path.isfile(p):
            continue
        with open(p, "rb") as f:
            data = f.read()
        if parse(data) is not None:
            out[name] = data
    return out


def linkage_of(d):
    with open(STATIC_LIST) as f:
        listed, bad = static_list(f.read())
    return bad + linkage_problems(programs_of(d), listed)


class Fixture:
    def __init__(self, needed, program=False, init=True, fini=True, tls=False, relocs=(), imports=(), versions=(b"LIBOS_1",)):
        self.needed, self.program, self.init, self.fini, self.tls, self.relocs, self.imports = needed, program, init, fini, tls, relocs, imports
        self.versions = list(versions)


R_RISCV_64, R_RISCV_JUMP_SLOT, R_RISCV_TLS_DTPMOD64, R_RISCV_TLS_DTPREL64, R_RISCV_TLS_TPREL64 = 2, 5, 7, 9, 11


# The dynamic modules the build makes (`scripts/build_dynamic.py`), with the DT_NEEDED of each in order: the diamond of DL1's fixtures, which the loader's
# tests run. Each has constructors or destructors, and `cdyn` and `libdyna.so` have thread-locals.
FIXTURES = {
    "libdyna.so": Fixture([b"libos.so"], tls=True, relocs=(R_RISCV_64, R_RISCV_JUMP_SLOT, R_RISCV_TLS_DTPMOD64, R_RISCV_TLS_DTPREL64)),
    "libdynb.so": Fixture([b"libdyna.so", b"libos.so"], relocs=(R_RISCV_64, R_RISCV_JUMP_SLOT, R_RISCV_TLS_DTPMOD64, R_RISCV_TLS_DTPREL64)),
    # the loader's tests' programs: `dyntest` also binds a test hook of `libos.so`, and `dynmissing` needs a library that is shipped nowhere
    "dynversion": Fixture([b"libdyna.so", b"libos.so"], program=True, fini=False),
    "dyntest": Fixture([b"libdyna.so", b"libos.so"], program=True, init=False, versions=[b"LIBOS_1", b"LIBOS_PRIVATE"]),
    "dynmissing": Fixture([b"libgone.so", b"libos.so"], program=True, fini=False),
    "cdyn": Fixture([b"libdynb.so", b"libdyna.so", b"libos.so"], program=True, tls=True, relocs=(R_RISCV_64, R_RISCV_JUMP_SLOT, R_RISCV_TLS_TPREL64),
                    # (the compiler's builtins are linked in statically, and must not take `mem*` from the library)
                    imports=(b"memcpy",)),
    # DL7: `dlopen`'s test program and what it loads, and the two upstream oracles
    "dltest": Fixture([b"libos.so"], program=True, init=False, fini=False, versions=[b"LIBOS_1", b"LIBOS_PRIVATE"]),
    "libplugdep.so": Fixture([b"libos.so"]),
    "libplug.so": Fixture([b"libplugdep.so", b"libos.so"], tls=True),
    "libglob.so": Fixture([b"libos.so"], fini=False),
    "libmiss.so": Fixture([b"libgone.so", b"libos.so"], init=False, fini=False, versions=[]),
    "libbigtls.so": Fixture([b"libos.so"], tls=True, fini=False),
    "lua-hello.so": Fixture([b"libos.so"], init=False, fini=False, versions=[]),
    "sqlite-double.so": Fixture([b"libos.so"], init=False, fini=False, versions=[]),
    # Rust, on `os` alone
    "oshello": Fixture([b"libos.so"], program=True, init=False, fini=False),
}


def program_problems(path, name):
    """What a built dynamic program that is no fixture is held to: the rules of every program, `libos.so` for its one library, and no test hook of it
    unless it tests the library."""
    if not os.path.isfile(path):
        return ["not built"]
    with open(path, "rb") as f:
        data = f.read()
    if parse(data) is None:
        return ["not an ELF file"]
    phs = parse(data)[1]
    bad = problems_of(data)[0] + private_problems(name, data) + system_problems(name, data)
    bad += loader_problems(dynamic_tags(data, phs)[0])
    if not any(p[0] == PT_INTERP for p in phs):
        bad.append("no PT_INTERP")
    tags, needed = dynamic_tags(data, phs)
    if [string_at(data, phs, tags, n) for n in needed] != [b"libos.so"]:
        bad.append("DT_NEEDED is not libos.so alone")
    return bad


def loader_problems(tags):
    """What `dynload` refuses of a module: DT_INIT, DT_FINI, DT_REL, and no GNU hash table."""
    bad = [f"{what}, which the loader refuses" for tag, what in ((DT_INIT, "DT_INIT"), (DT_FINI, "DT_FINI"), (DT_REL, "DT_REL")) if tag in tags]
    if DT_GNU_HASH not in tags:
        bad.append("no DT_GNU_HASH (link with --hash-style=gnu)")
    return bad


def fixture_problems_of(name, data, want):
    """(problems, a line saying what the module is) of one fixture. `problems_of`'s rules, and: what the loader takes (`dynload` refuses DT_INIT, DT_FINI
    and DT_REL, and needs a GNU hash table), and what the fixture is there to exercise."""
    if parse(data) is None:
        return ["not an ELF file"], ""
    _etype, phs = parse(data)
    bad = problems_of(data)[0]
    tags, needed = dynamic_tags(data, phs)
    string = lambda off: string_at(data, phs, tags, off)
    interp = [data[p[2] : p[2] + p[4]] for p in phs if p[0] == PT_INTERP]
    needed = [string(n) for n in needed]
    versions = version_needs(data, phs, tags)
    if interp != ([INTERPRETER] if want.program else []):
        bad.append(f"its interpreter is {interp}")
    if needed != want.needed:
        bad.append(f"DT_NEEDED is {needed}, want {want.needed}")
    if sorted(versions) != want.versions:
        bad.append(f"the version needs of libos.so are {versions}, want {want.versions}")
    soname = string(tags[DT_SONAME]) if DT_SONAME in tags else None
    if not want.program and soname != name.encode():
        bad.append(f"DT_SONAME is {soname}")
    bad += loader_problems(tags)
    for has, tag, what in ((want.init, DT_INIT_ARRAY, "DT_INIT_ARRAY"), (want.fini, DT_FINI_ARRAY, "DT_FINI_ARRAY")):
        if has and tag not in tags:
            bad.append(f"no {what}")
    if want.tls and not any(p[0] == PT_TLS for p in phs):
        bad.append("no PT_TLS")
    kinds, imported = set(), set()
    symtab = tags.get(DT_SYMTAB, 0)
    for table, size in ((DT_RELA, DT_RELASZ), (DT_JMPREL, DT_PLTRELSZ)):
        where = file_offset(phs, tags.get(table, 0), tags.get(size, 0)) if tags.get(size, 0) else None
        if where is not None:
            for _, info, _ in struct.iter_unpack("<QQQ", data[where[0] : where[0] + tags[size]]):
                kinds.add(info & 0xFFFFFFFF)
                sym = file_offset(phs, symtab + (info >> 32) * 24, 24)
                if sym is not None:
                    off, _, _, shndx = struct.unpack_from("<IBBH", data, sym[0])
                    if shndx == 0:
                        imported.add(string(off))
    missing = [k for k in want.relocs if k not in kinds]
    if missing:
        bad.append(f"no relocation of type {missing}")
    if [n for n in want.imports if n not in imported]:
        bad.append(f"it does not import {[n for n in want.imports if n not in imported]}")
    text = lambda names: ", ".join(n.rstrip(b"\0").decode(errors="replace") for n in names) or "none"
    return bad, f"{name}: interpreter {text(interp)}; needs {text(needed)}; libos.so versions {text(versions or [])}"


def fixture_problems(d, report=False, fixtures=FIXTURES):
    """The problems of the dynamic fixtures in directory `d`, which must all be there."""
    bad = []
    for name, want in fixtures.items():
        p = os.path.join(d, name)
        if not os.path.isfile(p):
            bad.append(f"{name}: not built")
            continue
        with open(p, "rb") as f:
            found, line = fixture_problems_of(name, f.read(), want)
        bad += [f"{name}: {m}" for m in found]
        if report and line:
            print(line)
    return bad


def self_test():
    def image(etype=3, relro=True, textrel=False, now=True, words=(0x2000,), text_word=None):
        # one RX segment at 0 (file 0x1000), one RW segment at 0x2000 (file 0x2000): the dynamic section at 0x2000, a packed table at 0x2100
        phdr = lambda t, f, o, v, fs, ms: struct.pack("<IIQQQQQQ", t, f, o, v, v, fs, ms, 4096)
        phs = [phdr(PT_LOAD, 5, 0x1000, 0, 0x800, 0x800), phdr(PT_LOAD, 6, 0x2000, 0x2000, 0x400, 0x1000), phdr(PT_DYNAMIC, 6, 0x2000, 0x2000, 80, 80)]
        if relro:
            phs.append(phdr(PT_GNU_RELRO, 4, 0x2000, 0x2000, 0x400, 0x1000))
        data = bytearray(0x2400)
        data[:4] = b"\x7fELF"
        struct.pack_into("<H", data, 16, etype)
        struct.pack_into("<Q", data, 32, 64)
        struct.pack_into("<HH", data, 54, 56, len(phs))
        for i, ph in enumerate(phs):
            data[64 + i * 56 : 64 + (i + 1) * 56] = ph
        ws = list(words) + ([text_word] if text_word is not None else [])
        table = b"".join(struct.pack("<Q", w) for w in sorted(ws))  # (address entries only)
        data[0x2100 : 0x2100 + len(table)] = table
        dyn = [(DT_RELR, 0x2100), (DT_RELRSZ, len(table))]
        if now:
            dyn.append((DT_FLAGS, DF_BIND_NOW))
        if textrel:
            dyn.append((DT_TEXTREL, 0))
        dyn.append((DT_NULL, 0))
        for i, (t, v) in enumerate(dyn):
            struct.pack_into("<QQ", data, 0x2000 + i * 16, t, v)
        return bytes(data)

    def dynamic(interp=b"libos.so\0", needed=(b"libos.so",), version=b"LIBOS_1", version_of=b"libos.so", copy=False, plt_text=False, imports=(), init=False):
        # one RW segment holding everything: strings, the dynamic section, the version needs and a relocation table
        strings, at = bytearray(b"\0"), {}
        nodes = [version] + sorted({n for _, n in imports} - {version})
        for s in (*needed, version_of, *nodes, *[name for name, _ in imports]):
            if s not in at:
                at[s] = len(strings)
                strings += s + b"\0"
        phdr = lambda t, f, o, v, fs, ms: struct.pack("<IIQQQQQQ", t, f, o, v, v, fs, ms, 4096)
        phs = [
            phdr(PT_INTERP, 4, 0x2700, 0x2700, len(interp), len(interp)),
            phdr(PT_LOAD, 5, 0x1000, 0, 0x800, 0x800),
            phdr(PT_LOAD, 6, 0x2000, 0x2000, 0x800, 0x1000),
            phdr(PT_DYNAMIC, 6, 0x2000, 0x2000, 0x100, 0x100),
            phdr(PT_GNU_RELRO, 4, 0x2000, 0x2000, 0x800, 0x1000),
        ]
        data = bytearray(0x3000)
        data[:4] = b"\x7fELF"
        struct.pack_into("<H", data, 16, 3)
        struct.pack_into("<Q", data, 32, 64)
        struct.pack_into("<HH", data, 54, 56, len(phs))
        for i, ph in enumerate(phs):
            data[64 + i * 56 : 64 + (i + 1) * 56] = ph
        data[0x2700 : 0x2700 + len(interp)] = interp
        data[0x2200 : 0x2200 + len(strings)] = strings
        struct.pack_into("<HHIII", data, 0x2400, 1, len(nodes), at[version_of], 16, 0)
        for i, node in enumerate(nodes):
            struct.pack_into("<IHHII", data, 0x2410 + i * 16, 0, 0, 2 + i, at[node], 16 if i + 1 < len(nodes) else 0)
        # (`.dynsym`, `.gnu.version` and the section headers that find them: what `system_problems` reads)
        for i, (name, node) in enumerate(imports, 1):
            struct.pack_into("<IBBHQQ", data, 0x2800 + i * 24, at[name], 0x10, 0, 0, 0, 0)
            struct.pack_into("<H", data, 0x2900 + i * 2, 2 + nodes.index(node))
        secs = [(0, 0, 0, 0), (3, 0x2200, len(strings), 0), (SHT_DYNSYM, 0x2800, 24 * (len(imports) + 1), 1), (SHT_VERSYM, 0x2900, 2 * (len(imports) + 1), 2),
                (SHT_VERNEED, 0x2400, 16 + 16 * len(nodes), 1)]
        struct.pack_into("<Q", data, 40, 0x2A00)
        struct.pack_into("<HH", data, 58, 64, len(secs))
        for i, (t, off, size, link) in enumerate(secs):
            struct.pack_into("<IIQQQQI", data, 0x2A00 + i * 64, 0, t, 0, 0, off, size, link)
        # a symbolic relocation (R_RISCV_64) and a PLT one (R_RISCV_JUMP_SLOT), or a copy
        struct.pack_into("<QQQ", data, 0x2500, 0x2600, 1 << 32 | (R_RISCV_COPY if copy else 2), 0)
        struct.pack_into("<QQQ", data, 0x2520, 0x100 if plt_text else 0x2608, 1 << 32 | 5, 0)
        dyn = [(DT_NEEDED, at[n]) for n in needed]
        dyn += [(DT_STRTAB, 0x2200), (DT_STRSZ, len(strings)), (DT_RELA, 0x2500), (DT_RELASZ, 24), (DT_JMPREL, 0x2520), (DT_PLTRELSZ, 24)]
        dyn += [(DT_VERNEED, 0x2400), (DT_VERNEEDNUM, 1), (DT_FLAGS, DF_BIND_NOW)] + ([(DT_INIT_ARRAY, 0x2600)] if init else []) + [(DT_NULL, 0)]
        for i, (t, v) in enumerate(dyn):
            struct.pack_into("<QQ", data, 0x2000 + i * 16, t, v)
        return bytes(data)

    dyn = lambda **kw: problems_of(dynamic(**kw))[0]
    assert dyn() == [], dyn()
    assert dyn(needed=(b"liba.so", b"libos.so")) == [], dyn(needed=(b"liba.so", b"libos.so"))
    assert any("interpreter" in m for m in dyn(interp=b"/lib/ld.so\0"))
    assert any("interpreter" in m for m in dyn(interp=b"libos.so"))
    assert any("needs libos.so" in m for m in dyn(needed=(b"liba.so",)))
    assert private_problems("cdyn", dynamic(version=b"LIBOS_PRIVATE")) and private_problems("cdyn", dynamic()) == []
    assert private_problems("ctest", dynamic(version=b"LIBOS_PRIVATE")) == []
    assert any("version" in m for m in dyn(version=b"GLIBC_2.27"))
    assert any("version" in m for m in dyn(version_of=b"liba.so", needed=(b"liba.so", b"libos.so")))
    assert any("copy relocation" in m for m in dyn(copy=True))
    assert any("-z text" in m for m in dyn(plt_text=True)), dyn(plt_text=True)

    # DL8: a program of the system set binds `LIBOS_SYSTEM` and `mem*`, and nothing else of the library
    of_system = lambda *imports, **kw: system_problems("clockd", dynamic(version=b"LIBOS_SYSTEM", imports=imports, **kw))
    ok_imports = ((b"__libos_sys_alloc", b"LIBOS_SYSTEM"), (b"memcpy", b"LIBOS_1"))
    assert of_system(*ok_imports) == [], of_system(*ok_imports)
    assert any("binds malloc@LIBOS_1" in m for m in of_system(*ok_imports, (b"malloc", b"LIBOS_1")))
    assert any("binds memchr" in m for m in of_system((b"memchr", b"LIBOS_1")))
    assert any("binds open@" in m for m in of_system((b"open", b"LIBOS_PRIVATE")))
    assert any("not libos.so alone" in m for m in of_system(needed=(b"liba.so", b"libos.so")))
    assert any("not dynamic" in m for m in system_problems("clockd", image()))
    # (every daemon and tool of the system set, and not `init`, which is static)
    assert {"clockd", "launcher", "memfsd", "netd", "sh", "ping", "netinfo"} <= set(SYSTEM_PROGRAMS) and "init" not in SYSTEM_PROGRAMS, SYSTEM_PROGRAMS
    assert any("binds malloc@LIBOS_1" in m for m in system_problems("sh", dynamic(imports=((b"malloc", b"LIBOS_1"),))))
    assert any("not dynamic" in m for m in system_problems("sh", image()))
    # (a tool that starts as a C program binds the C calls and the surface, no test hook)
    of_ping = lambda *imports, **kw: system_problems("ping", dynamic(version=b"LIBOS_SYSTEM", imports=imports, **kw))
    assert of_ping((b"write", b"LIBOS_1"), (b"__libos_sys_namespace", b"LIBOS_SYSTEM"), init=True) == []
    assert any("binds open@LIBOS_PRIVATE" in m for m in of_ping((b"open", b"LIBOS_PRIVATE")))
    assert system_problems("spin", dynamic(imports=((b"malloc", b"LIBOS_1"),))) == []
    assert any("needs LIBOS_SYSTEM" in m for m in system_problems("lua-dyn", dynamic(version=b"LIBOS_SYSTEM")))
    assert any("DT_INIT_ARRAY" in m for m in of_system(*ok_imports, init=True))

    # a fixture is held to what it is: the synthetic program has none of the loader's tables, and none is there in an empty directory
    want = Fixture([b"liba.so", b"libos.so"], program=True, tls=True, relocs=(R_RISCV_TLS_TPREL64,))
    module, line = fixture_problems_of("cdyn", dynamic(), want)
    assert "interpreter libos.so" in line and "needs libos.so" in line and "LIBOS_1" in line, line
    for what in ("DT_NEEDED", "DT_GNU_HASH", "DT_INIT_ARRAY", "DT_FINI_ARRAY", "PT_TLS", "relocation of type"):
        assert any(what in m for m in module), (what, module)
    assert any("not built" in m for m in fixture_problems(os.path.dirname(os.path.abspath(__file__)))), "no fixture is a script"

    # an ordinary program is held to the loader's tables and binds no system surface
    with tempfile.NamedTemporaryFile() as f:
        f.write(dynamic(version=b"LIBOS_SYSTEM"))
        f.flush()
        said = program_problems(f.name, "lua")
    assert any("needs LIBOS_SYSTEM" in m for m in said) and any("DT_GNU_HASH" in m for m in said), said
    assert any("DT_FINI" in m for m in loader_problems({DT_FINI: 0, DT_GNU_HASH: 0}))

    listed, said = static_list("# c\ninit: why\n\nsh: why\n")
    assert listed == {"init": "why", "sh": "why"} and said == []
    assert static_list("init:\n")[1] and static_list("a: x\na: y\n")[1]
    assert linkage_problems({"init": image(), "ls": dynamic()}, {"init": "why"}) == []
    assert any("does not list" in m for m in linkage_problems({"ls": image()}, {}))
    assert any("lists it" in m for m in linkage_problems({"sh": dynamic()}, {"sh": "why"}))
    assert any("does not have" in m for m in linkage_problems({}, {"gone": "why"}))

    ok = lambda **kw: problems_of(image(**kw))[0]
    assert ok() == [], ok()
    assert any("not a static-PIE" in m for m in ok(etype=2))
    assert any("PT_GNU_RELRO" in m for m in ok(relro=False))
    assert any("BIND_NOW" in m for m in ok(now=False))
    assert any("DT_TEXTREL" in m for m in ok(textrel=True))
    assert any("-z text" in m for m in ok(text_word=0x100)), ok(text_word=0x100)
    assert relr_words(struct.pack("<QQ", 0x2200, 0b1011)) == [0x2200, 0x2208, 0x2218]
    print("check_pie self-test passed")


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        self_test()
        sys.exit(0)
    if "--linkage" in sys.argv:
        bad = linkage_of(sys.argv[1])
        if bad:
            sys.exit("check_pie:\n" + "\n".join(bad))
        print("check_pie: every program is dynamic but the ones static_programs.txt lists")
        sys.exit(0)
    if "--fixtures" in sys.argv:
        bad = fixture_problems(sys.argv[1], report=True)
        if bad:
            sys.exit("\n".join(bad))
        print(f"check_pie: the {len(FIXTURES)} dynamic fixtures are as the loader's tests need them")
        sys.exit(0)
    n, bad = problems(sys.argv[1], "--stats" in sys.argv)
    if n == 0:
        sys.exit(f"no programs found in {sys.argv[1]}")
    if bad:
        sys.exit("\n".join(bad))
    print(f"check_pie: {n} programs, every one position-independent with RELRO, linked -z now and -z text")
