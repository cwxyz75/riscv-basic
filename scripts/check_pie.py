#!/usr/bin/env python3
"""Build check of every user program in a directory (HD2, DL2): each is a static-PIE (`e_type` ET_DYN, no PT_INTERP) linked with `-z relro -z now -z text`:

  * a PT_GNU_RELRO that lies inside one writable PT_LOAD, and `DT_FLAGS` with BIND_NOW;
  * no `DT_TEXTREL` and no `DF_TEXTREL`, and no relocation (RELA or packed RELR) on a word outside the file bytes of a writable PT_LOAD: nothing
    relocates read-only memory (the link would have failed, and `kcore::elf` refuses such an image).

Usage: check_pie.py DIR [--stats] | --self-test. `--stats` prints, for each program, the size of the packed table and what the same relocations take as RELA."""
import os
import struct
import sys

PROGRAMS_SKIP = {"build", "deps", "examples", "incremental"}
PT_LOAD, PT_DYNAMIC, PT_INTERP, PT_GNU_RELRO = 1, 2, 3, 0x6474E552
PF_W = 2
DT_NULL, DT_RELA, DT_RELASZ, DT_TEXTREL, DT_FLAGS = 0, 7, 8, 22, 30
DT_RELRSZ, DT_RELR = 35, 36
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
    if etype != 3 or any(p[0] == PT_INTERP for p in phs):
        return [f"e_type {etype}{' with PT_INTERP' if any(p[0] == PT_INTERP for p in phs) else ''}, not a static-PIE"], (0, 0, 0)
    relro = [p for p in phs if p[0] == PT_GNU_RELRO]
    if len(relro) != 1:
        bad.append(f"{len(relro)} PT_GNU_RELRO headers (want 1: link with -z relro)")
    else:
        _, _, _, va, _, memsz = relro[0]
        if not any(p[0] == PT_LOAD and p[1] & PF_W and p[3] <= va and va + memsz <= p[3] + p[5] for p in phs):
            bad.append("PT_GNU_RELRO is not inside a writable PT_LOAD")
    dyn = [p for p in phs if p[0] == PT_DYNAMIC]
    tags = {}
    if len(dyn) == 1:
        _, _, off, _, filesz, _ = dyn[0]
        for tag, val in struct.iter_unpack("<QQ", data[off : off + filesz]):
            if tag == DT_NULL:
                break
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
    if tags.get(DT_RELASZ, 0) and DT_RELA in tags:
        where = file_offset(phs, tags[DT_RELA], tags[DT_RELASZ])
        if where is None:
            bad.append("the relocation table is outside the file bytes of every segment")
        else:
            for off, _info, _add in struct.iter_unpack("<QQQ", data[where[0] : where[0] + tags[DT_RELASZ]]):
                words.append(off)
            rela_n = tags[DT_RELASZ]
    for w in words:
        where = file_offset(phs, w, 8)
        if where is None or not where[1] & PF_W:
            bad.append(f"relocation of the word at {w:#x}, which is not in a writable segment (-z text)")
            break
    return bad, (relr_n, rela_n, len(words))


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
        bad += [f"{name}: {m}" for m in b]
        if stats:
            print(f"{name}: {count} relocations, packed table {relr} bytes, RELA table {rela} bytes (as RELA they would take {24 * count})")
    return n, bad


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
    n, bad = problems(sys.argv[1], "--stats" in sys.argv)
    if n == 0:
        sys.exit(f"no programs found in {sys.argv[1]}")
    if bad:
        sys.exit("\n".join(bad))
    print(f"check_pie: {n} programs, every one a static-PIE with RELRO, linked -z now and -z text")
