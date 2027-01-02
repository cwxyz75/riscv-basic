//! The ELF parser: hand-built images for every accept and reject rule, and a mutation
//! fuzz showing it never panics and only ever returns images that are safe to map.
mod common;
use abi::user::{BASE, TOP};
use common::{Rng, SEEDS};
use kshared::elf::*;
use kshared::perms::Perms;

const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;

#[derive(Clone, Copy)]
struct Ph {
    kind: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
}

fn load(flags: u32, offset: u64, vaddr: u64, filesz: u64, memsz: u64) -> Ph {
    Ph {
        kind: 1,
        flags,
        offset,
        vaddr,
        filesz,
        memsz,
    }
}

/// A minimal ELF64: header, program headers right after it, then `body` bytes.
fn build(entry: u64, phs: &[Ph], body: usize) -> Vec<u8> {
    let mut b = vec![0u8; 64];
    b[..4].copy_from_slice(b"\x7fELF");
    b[4] = 2; // 64-bit
    b[5] = 1; // little endian
    b[6] = 1;
    b[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    b[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[24..32].copy_from_slice(&entry.to_le_bytes());
    b[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
    b[52..54].copy_from_slice(&64u16.to_le_bytes());
    b[54..56].copy_from_slice(&56u16.to_le_bytes());
    b[56..58].copy_from_slice(&(phs.len() as u16).to_le_bytes());
    for p in phs {
        let mut h = vec![0u8; 56];
        h[0..4].copy_from_slice(&p.kind.to_le_bytes());
        h[4..8].copy_from_slice(&p.flags.to_le_bytes());
        h[8..16].copy_from_slice(&p.offset.to_le_bytes());
        h[16..24].copy_from_slice(&p.vaddr.to_le_bytes());
        h[24..32].copy_from_slice(&p.vaddr.to_le_bytes());
        h[32..40].copy_from_slice(&p.filesz.to_le_bytes());
        h[40..48].copy_from_slice(&p.memsz.to_le_bytes());
        h[48..56].copy_from_slice(&4096u64.to_le_bytes());
        b.extend(h);
    }
    b.resize(b.len() + body, 0xaa);
    b
}

/// A good program: text at 0x10000 (file offset 0x1000), data+bss at 0x12000.
fn good() -> Vec<u8> {
    let phs = [
        load(PF_R | PF_X, 0x1000, 0x1_0000, 0x800, 0x800),
        load(PF_R | PF_W, 0x2000, 0x1_2000, 0x100, 0x3000),
    ];
    let mut b = build(0x1_0010, &phs, 0x2200);
    // make sure the file is long enough for both segments
    b.resize(0x2100, 0xaa);
    b
}

#[test]
fn a_good_image_parses_to_exactly_these_segments() {
    let img = parse(&good()).unwrap();
    assert_eq!(img.entry, 0x1_0010);
    assert_eq!(
        img.segments.as_slice(),
        &[
            Segment {
                vaddr: 0x1_0000,
                memsz: 0x800,
                filesz: 0x800,
                offset: 0x1000,
                perms: Perms {
                    read: true,
                    write: false,
                    exec: true,
                    user: true
                }
            },
            Segment {
                vaddr: 0x1_2000,
                memsz: 0x3000,
                filesz: 0x100,
                offset: 0x2000,
                perms: Perms {
                    read: true,
                    write: true,
                    exec: false,
                    user: true
                }
            },
        ]
    );
    assert_eq!(img.segments[0].pages(), (0x10, 0x11));
    assert_eq!(
        img.segments[1].pages(),
        (0x12, 0x15),
        "0x3000 bytes at a page boundary: three pages"
    );
}

fn expect(bytes: Vec<u8>, want: ElfError) {
    assert_eq!(parse(&bytes), Err(want));
}

#[test]
fn every_rule_has_a_rejection() {
    let ok = good();
    expect(ok[..63].to_vec(), ElfError::TooShort);
    let mut b = ok.clone();
    b[0] = 0;
    expect(b, ElfError::BadMagic);
    let mut b = ok.clone();
    b[4] = 1;
    expect(b, ElfError::NotElf64);
    let mut b = ok.clone();
    b[5] = 2;
    expect(b, ElfError::NotLittleEndian);
    let mut b = ok.clone();
    b[16] = 4; // ET_CORE (ET_DYN is a static-PIE now: HD2)
    expect(b, ElfError::BadType);
    let mut b = ok.clone();
    b[18] = 62; // x86-64
    expect(b, ElfError::BadMachine);
    let mut b = ok.clone();
    b[20] = 2;
    expect(b, ElfError::BadVersion);
    let mut b = ok.clone();
    b[54] = 32; // phentsize
    expect(b, ElfError::BadProgramHeaders);
    let mut b = ok.clone();
    b[56..58].copy_from_slice(&1171u16.to_le_bytes()); // 1,171 program headers: 65,576 bytes of table, over Linux's 64 KiB
    expect(b, ElfError::TooManySegments);
    let mut b = ok.clone();
    b[32..40].copy_from_slice(&u64::MAX.to_le_bytes()); // phoff overflows
    expect(b, ElfError::BadProgramHeaders);
    let mut b = ok.clone();
    b[32..40].copy_from_slice(&(ok.len() as u64 - 10).to_le_bytes()); // table runs off the end
    expect(b, ElfError::BadProgramHeaders);
    // segments
    let img = |phs: &[Ph], entry| {
        let mut b = build(entry, phs, 0x4000);
        b.resize(0x4000, 0);
        b
    };
    let text = || load(PF_R | PF_X, 0x1000, 0x1_0000, 0x100, 0x100);
    expect(
        img(
            &[load(PF_R | PF_W | PF_X, 0x1000, 0x1_0000, 0x100, 0x100)],
            0x1_0000,
        ),
        ElfError::WriteExec,
    );
    expect(
        img(
            &[load(PF_W | PF_X, 0x1000, 0x1_0000, 0x100, 0x100)],
            0x1_0000,
        ),
        ElfError::WriteExec,
    );
    expect(
        img(&[load(PF_R, 0x1000, 0x1_0000, 0x200, 0x100)], 0x1_0000),
        ElfError::BadSegmentSize,
    );
    expect(
        img(
            &[load(PF_R | PF_X, 0x1000, BASE - 0x1000, 0x10, 0x10)],
            0x10,
        ),
        ElfError::SegmentOutsideUser,
    );
    expect(
        img(&[load(PF_R | PF_X, 0x1000, 0, 0x10, 0x10)], 0),
        ElfError::SegmentOutsideUser,
    );
    expect(
        img(
            &[load(PF_R | PF_X, 0x1000, TOP - 0x800, 0x10, 0x1000)],
            TOP - 0x800,
        ),
        ElfError::SegmentOutsideUser,
    );
    expect(
        img(
            &[load(PF_R | PF_X, 0x1000, u64::MAX - 8, 0x10, 0x100)],
            0x10,
        ),
        ElfError::SegmentOutsideUser,
    );
    expect(
        img(
            &[load(PF_R | PF_X, 0x1000, 0xffff_ffff_8020_0000, 0x10, 0x10)],
            0xffff_ffff_8020_0000,
        ),
        ElfError::SegmentOutsideUser,
    );
    expect(
        img(
            &[load(PF_R | PF_X, 0x3f00, 0x1_0000, 0x200, 0x200)],
            0x1_0000,
        ),
        ElfError::SegmentOutsideFile,
    );
    expect(
        img(
            &[load(PF_R | PF_X, u64::MAX - 4, 0x1_0000, 0x10, 0x10)],
            0x1_0000,
        ),
        ElfError::SegmentOutsideFile,
    );
    expect(
        img(&[load(PF_R | PF_X, 0x1010, 0x1_0000, 0x10, 0x10)], 0x1_0000),
        ElfError::SegmentMisaligned,
    );
    expect(
        img(&[load(PF_R | PF_X, 0, 0, 0, 0)], 0x1_0000),
        ElfError::NoLoadSegments,
    );
    expect(img(&[], 0x1_0000), ElfError::NoLoadSegments);
    expect(
        img(
            &[
                load(PF_R | PF_X, 0x1000, 0x1_0000, 0x10, 0x10),
                load(PF_R, 0x2800, 0x1_0800, 0x10, 0x10),
            ],
            0x1_0000,
        ),
        ElfError::Overlap,
    );
    expect(
        img(
            &[
                text(),
                load(PF_R | PF_W, 0x2000, 0x1_0000 + 0x1000, 0x10, 0x2000),
                load(PF_R, 0x3000, 0x1_2000, 0x10, 0x10),
            ],
            0x1_0000,
        ),
        ElfError::Overlap,
    );
    expect(img(&[text()], 0x2_0000), ElfError::EntryNotExecutable);
    expect(img(&[text()], 0x1_0100), ElfError::EntryNotExecutable); // one past the segment
    expect(
        img(&[load(PF_R | PF_W, 0x1000, 0x1_0000, 0x10, 0x10)], 0x1_0000),
        ElfError::EntryNotExecutable,
    );
    // (KLIM4: no size of its own: 800 MiB of segments is an image the job's quota decides on, not the parser)
    assert!(parse(&img(
        &[
            load(PF_R | PF_X, 0x1000, 0x1_0000, 0x10, 0x100_0000),
            load(PF_R, 0x1000, 0x400_0000, 0x10, 0x100_0000),
            load(PF_R, 0x2000, 0x800_0000, 0x10, 0x3000_0000),
        ],
        0x1_0000,
    ))
    .is_ok());
    // program header kinds
    let with = |kind: u32, flags: u32| {
        let mut b = img(
            &[
                text(),
                Ph {
                    kind,
                    flags,
                    offset: 0,
                    vaddr: 0,
                    filesz: 0,
                    memsz: 0,
                },
            ],
            0x1_0000,
        );
        b[56] = 2;
        b
    };
    expect(with(3, 0), ElfError::Dynamic); // PT_INTERP
    expect(with(2, 0), ElfError::Dynamic); // PT_DYNAMIC
    expect(with(0x6474_e551, PF_R | PF_W | PF_X), ElfError::ExecStack);
    assert!(
        parse(&with(0x6474_e551, PF_R | PF_W)).is_ok(),
        "a non-executable GNU_STACK is fine"
    );
    assert!(
        parse(&with(0x7000_0003, 0)).is_ok(),
        "unknown program headers (RISC-V attributes...) are ignored"
    );
}

#[test]
fn an_unaligned_start_within_a_page_is_allowed_when_offset_agrees() {
    // vaddr 0x10010 and offset 0x1010: same position within a page
    let b = {
        let mut b = build(
            0x1_0010,
            &[load(PF_R | PF_X, 0x1010, 0x1_0010, 0x20, 0x20)],
            0x2000,
        );
        b.resize(0x2000, 0);
        b
    };
    let img = parse(&b).unwrap();
    assert_eq!(img.segments[0].pages(), (0x10, 0x11));
}

#[test]
fn mutated_images_never_panic_and_accepted_ones_are_safe_to_map() {
    let base = good();
    for seed in 0..SEEDS * 10 {
        let mut rng = Rng::new(seed);
        let mut b = base.clone();
        for _ in 0..1 + rng.below(6) {
            match rng.below(4) {
                0 => {
                    let i = rng.below(b.len().min(200) as u64) as usize; // mostly in the headers
                    b[i] = rng.next() as u8;
                }
                1 => {
                    let i = rng.below(b.len() as u64) as usize;
                    b[i] ^= 1 << rng.below(8);
                }
                2 => b.truncate(rng.below(b.len() as u64 + 1) as usize),
                _ => {
                    let i = rng.below(b.len().saturating_sub(8).max(1) as u64) as usize;
                    if i + 8 <= b.len() {
                        b[i..i + 8].copy_from_slice(&rng.next().to_le_bytes());
                    }
                }
            }
        }
        let _ = abi_note(&b); // (AC1b: the note reader never panics on these either)
        if let Ok(img) = parse(&b) {
            for (i, s) in img.segments.iter().enumerate() {
                assert!(
                    img.pie || (s.vaddr >= BASE && s.vaddr + s.memsz <= TOP),
                    "seed {seed}: outside the user half"
                );
                assert!(
                    s.filesz <= s.memsz && s.offset + s.filesz <= b.len() as u64,
                    "seed {seed}: outside the file"
                );
                assert!(!(s.perms.write && s.perms.exec), "seed {seed}: W+X");
                assert!(s.perms.user && s.perms.read, "seed {seed}");
                for t in &img.segments[..i] {
                    let ((a0, a1), (b0, b1)) = (s.pages(), t.pages());
                    assert!(a1 <= b0 || b1 <= a0, "seed {seed}: overlapping pages");
                }
            }
            assert!(
                img.segments
                    .iter()
                    .any(|s| s.perms.exec && (s.vaddr..s.vaddr + s.memsz).contains(&img.entry)),
                "seed {seed}: entry"
            );
        }
    }
}

#[test]
fn a_segment_may_not_touch_the_stack_or_its_guard_page() {
    use abi::user::{STACK_RESERVE_PAGES, STACK_TOP};
    let stack_lo = STACK_TOP - STACK_RESERVE_PAGES * 4096; // lowest stack page
    let guard = stack_lo - 4096;
    let seg = |vaddr: u64, memsz: u64| {
        let mut b = build(
            vaddr,
            &[load(PF_R | PF_X, 0x1000, vaddr, 0x10, memsz)],
            0x2000,
        );
        b.resize(0x2000, 0);
        b
    };
    assert!(
        parse(&seg(guard - 4096, 4096)).is_ok(),
        "ends right below the guard page"
    );
    expect(seg(guard - 4096, 4097), ElfError::OverlapsStack);
    expect(seg(guard, 4096), ElfError::OverlapsStack);
    expect(seg(stack_lo, 4096), ElfError::OverlapsStack);
    expect(seg(STACK_TOP - 4096, 4096), ElfError::OverlapsStack);
    assert!(
        parse(&seg(STACK_TOP, 4096)).is_ok(),
        "above the stack top is fine"
    );
}

// ---- HD2: static-PIE (ET_DYN) images ----

const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_RELAENT: u64 = 9;

/// A static-PIE: text at 0x0 (file 0x1000), data at 0x2000 (file 0x2000) holding a dynamic section at 0x2000, a relocation table at 0x2100 and a packed
/// one (RELR) at 0x2180 (16 entries at most), then the words the relocations name from 0x2200. `dynamic` is the dynamic section's entries, `relas` the
/// relocations as (offset, info, addend).
fn pie(dynamic: &[(u64, u64)], relas: &[(u64, u64, u64)]) -> Vec<u8> {
    pie_ex(dynamic, relas, &[], &[], &[])
}

/// [`pie`] with a packed table (`relr`: the entries, 8 bytes each), the words a RELR relocation takes its addend from (`words`: link address, value) and
/// `extra` program headers (a PT_GNU_RELRO, say).
fn pie_ex(
    dynamic: &[(u64, u64)],
    relas: &[(u64, u64, u64)],
    relr: &[u64],
    words: &[(u64, u64)],
    extra: &[Ph],
) -> Vec<u8> {
    pie_sized(dynamic, relas, relr, words, extra, 0x400)
}

/// [`pie_ex`] with `data_filesz` bytes of file in the data segment (0x400 in the others: the tests that name its end).
fn pie_sized(
    dynamic: &[(u64, u64)],
    relas: &[(u64, u64, u64)],
    relr: &[u64],
    words: &[(u64, u64)],
    extra: &[Ph],
    data_filesz: u64,
) -> Vec<u8> {
    let mut phs = vec![
        load(PF_R | PF_X, 0x1000, 0x0, 0x800, 0x800),
        load(PF_R | PF_W, 0x2000, 0x2000, data_filesz, 0x3000),
        Ph {
            kind: 2, // PT_DYNAMIC
            flags: PF_R | PF_W,
            offset: 0x2000,
            vaddr: 0x2000,
            filesz: (dynamic.len() * 16) as u64,
            memsz: (dynamic.len() * 16) as u64,
        },
    ];
    phs.extend(extra.iter().copied());
    let mut b = build(0x10, &phs, 0);
    b[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    b.resize(0x2000 + data_filesz as usize, 0);
    for (i, (tag, val)) in dynamic.iter().enumerate() {
        b[0x2000 + i * 16..0x2000 + i * 16 + 8].copy_from_slice(&tag.to_le_bytes());
        b[0x2000 + i * 16 + 8..0x2000 + i * 16 + 16].copy_from_slice(&val.to_le_bytes());
    }
    for (i, (off, info, add)) in relas.iter().enumerate() {
        let at = 0x2100 + i * 24;
        b[at..at + 8].copy_from_slice(&off.to_le_bytes());
        b[at + 8..at + 16].copy_from_slice(&info.to_le_bytes());
        b[at + 16..at + 24].copy_from_slice(&add.to_le_bytes());
    }
    for (i, e) in relr.iter().enumerate() {
        b[0x2180 + i * 8..0x2180 + i * 8 + 8].copy_from_slice(&e.to_le_bytes());
    }
    for (at, v) in words {
        // (text is at link address 0 in file bytes 0x1000.., data at 0x2000 in 0x2000..)
        let f = if *at < 0x800 { at + 0x1000 } else { *at } as usize;
        b[f..f + 8].copy_from_slice(&v.to_le_bytes());
    }
    b
}

fn good_dyn() -> Vec<(u64, u64)> {
    vec![
        (DT_RELA, 0x2100),
        (DT_RELASZ, 48),
        (DT_RELAENT, 24),
        (DT_NULL, 0),
    ]
}

fn good_pie() -> Vec<u8> {
    pie(&good_dyn(), &[(0x2200, 3, 0x40), (0x2208, 3, 0x1000)])
}

#[test]
fn a_static_pie_with_relative_relocations_is_accepted_and_reports_its_span() {
    let img = parse(&good_pie()).unwrap();
    assert!(img.pie);
    assert_eq!(img.entry, 0x10);
    assert_eq!(img.span, 0x5000, "the data segment ends at 0x2000 + 0x3000");
    assert_eq!(img.segments.len(), 2);
    assert_eq!(
        img.segments[0].vaddr, 0,
        "link addresses are offsets from the base"
    );
    // an ET_EXEC image is not one
    let e = parse(&good()).unwrap();
    assert!((!e.pie, e.span) == (true, 0));
}

/// The loader applies the relocations to its copy of the bytes of the writable segment they are in (DL2: only there; the read-only segments hold none).
#[test]
fn the_loader_applies_relocations_to_its_copy_of_the_segment() {
    let b = pie(&good_dyn(), &[(0x2200, 3, 0x40), (0x2300, 3, 0x1000)]);
    let img = parse(&b).unwrap();
    let base = 0x40_0000_0000u64;
    for seg in &img.segments {
        let mut buf = b[seg.offset as usize..(seg.offset + seg.filesz) as usize].to_vec();
        let before = buf.clone();
        img.relocate(seg, &mut buf, base);
        let word = |off: u64| {
            u64::from_le_bytes(buf[(off - seg.vaddr) as usize..][..8].try_into().unwrap())
        };
        if seg.vaddr == 0 {
            assert_eq!(buf, before, "the text has no relocation and is left alone");
        } else {
            assert_eq!(word(0x2200), base + 0x40);
            assert_eq!(word(0x2300), base + 0x1000);
            // a word that is no relocation stays as the file had it
            assert_eq!(word(0x2208), 0);
        }
        // a buffer that is not the segment's bytes is left alone
        let mut short = vec![0u8; 3];
        img.relocate(seg, &mut short, base);
        assert_eq!(short, vec![0u8; 3]);
    }
}

#[test]
fn a_static_pie_with_no_relocations_is_accepted() {
    let b = pie(&[(DT_NULL, 0)], &[]);
    assert!(parse(&b).unwrap().pie);
}

/// DL6: `libos.so` is a shared object that needs nothing from anyone: it names itself (`DT_SONAME`), binds its own symbols (`DT_SYMBOLIC`) and defines the
/// versions of what it exports (`DT_VERSYM`, `DT_VERDEF`, `DT_VERDEFNUM`). The loader of it reads none of them, and relocates it as any static-PIE. A version it
/// would need from another object is still refused, as a needed object is.
#[test]
fn a_self_contained_shared_object_parses() {
    const DT_SONAME: u64 = 14;
    const DT_SYMBOLIC: u64 = 16;
    const DT_VERSYM: u64 = 0x6fff_fff0;
    const DT_VERDEF: u64 = 0x6fff_fffc;
    const DT_VERDEFNUM: u64 = 0x6fff_fffd;
    const DT_VERNEED: u64 = 0x6fff_fffe;
    const DT_VERNEEDNUM: u64 = 0x6fff_ffff;
    let mut dynamic = vec![
        (DT_SONAME, 1),
        (DT_SYMBOLIC, 0),
        (DT_VERSYM, 0x2100),
        (DT_VERDEF, 0x2100),
        (DT_VERDEFNUM, 2),
    ];
    dynamic.extend(good_dyn());
    let img = parse(&pie(&dynamic, &[(0x2200, 3, 0x40), (0x2208, 3, 0x1000)])).unwrap();
    assert!(img.pie);
    for needs in [DT_NEEDED, DT_VERNEED, DT_VERNEEDNUM] {
        assert_eq!(
            parse(&pie(&[(needs, 1), (DT_NULL, 0)], &[])),
            Err(ElfError::Dynamic),
            "tag {needs:#x}"
        );
    }
}

#[test]
fn every_static_pie_rule_has_a_rejection() {
    let bad = |dynamic: &[(u64, u64)], relas: &[(u64, u64, u64)], want: ElfError| {
        assert_eq!(parse(&pie(dynamic, relas)), Err(want));
    };
    // a needed library, or any tag outside the allowed few
    bad(&[(DT_NEEDED, 1), (DT_NULL, 0)], &[], ElfError::Dynamic);
    bad(&[(17, 0x2100), (DT_NULL, 0)], &[], ElfError::Dynamic); // DT_REL
    bad(&[(23, 0x2100), (DT_NULL, 0)], &[], ElfError::Dynamic); // DT_JMPREL
                                                                // no terminating DT_NULL
    bad(
        &[(DT_RELA, 0x2100), (DT_RELASZ, 0), (DT_RELAENT, 24)],
        &[],
        ElfError::Dynamic,
    );
    // a wrong entry size, a table size that is not a whole number of entries
    bad(
        &[
            (DT_RELA, 0x2100),
            (DT_RELASZ, 24),
            (DT_RELAENT, 12),
            (DT_NULL, 0),
        ],
        &[(0x2200, 3, 0)],
        ElfError::Dynamic,
    );
    bad(
        &[
            (DT_RELA, 0x2100),
            (DT_RELASZ, 30),
            (DT_RELAENT, 24),
            (DT_NULL, 0),
        ],
        &[(0x2200, 3, 0)],
        ElfError::Dynamic,
    );
    // a relocation that is not R_RISCV_RELATIVE: R_RISCV_64 (2), a symbolic one (symbol 1 in the high word), type 0
    for info in [2u64, 3 | (1 << 32), 0] {
        bad(
            &[
                (DT_RELA, 0x2100),
                (DT_RELASZ, 24),
                (DT_RELAENT, 24),
                (DT_NULL, 0),
            ],
            &[(0x2200, info, 0)],
            ElfError::Relocation,
        );
    }
    // a word outside the file bytes of every segment (in the zero-filled tail, past the image, unaligned, straddling the end of the file bytes)
    for off in [0x2400u64, 0x5000, 0x2201, 0x23fc, 0x4ffc, u64::MAX - 3] {
        bad(
            &[
                (DT_RELA, 0x2100),
                (DT_RELASZ, 24),
                (DT_RELAENT, 24),
                (DT_NULL, 0),
            ],
            &[(off, 3, 0)],
            ElfError::Relocation,
        );
    }
    // an addend that points beyond the image
    bad(
        &[
            (DT_RELA, 0x2100),
            (DT_RELASZ, 24),
            (DT_RELAENT, 24),
            (DT_NULL, 0),
        ],
        &[(0x2200, 3, 0x5001)],
        ElfError::Relocation,
    );
    // a table that is not in the file bytes of a loaded segment
    bad(
        &[
            (DT_RELA, 0x4000),
            (DT_RELASZ, 24),
            (DT_RELAENT, 24),
            (DT_NULL, 0),
        ],
        &[(0x2200, 3, 0)],
        ElfError::Relocation,
    );
    bad(
        &[
            (DT_RELA, u64::MAX - 8),
            (DT_RELASZ, 24),
            (DT_RELAENT, 24),
            (DT_NULL, 0),
        ],
        &[(0x2200, 3, 0)],
        ElfError::Relocation,
    );
}

#[test]
fn a_dynamic_section_is_refused_in_a_fixed_image_and_an_interpreter_everywhere() {
    // ET_EXEC with a PT_DYNAMIC: still the old refusal
    let phs = [
        load(PF_R | PF_X, 0x1000, 0x1_0000, 0x800, 0x800),
        Ph {
            kind: 2,
            flags: PF_R,
            offset: 0x2000,
            vaddr: 0x1_2000,
            filesz: 16,
            memsz: 16,
        },
    ];
    let b = build(0x1_0010, &phs, 0x2200);
    assert_eq!(parse(&b), Err(ElfError::Dynamic));
    // a static-PIE with a PT_INTERP
    let phs = [
        load(PF_R | PF_X, 0x1000, 0x0, 0x800, 0x800),
        Ph {
            kind: 3,
            flags: PF_R,
            offset: 0,
            vaddr: 0,
            filesz: 0,
            memsz: 0,
        },
    ];
    let mut b = build(0x10, &phs, 0x2200);
    b[16..18].copy_from_slice(&3u16.to_le_bytes());
    assert_eq!(parse(&b), Err(ElfError::Dynamic));
    // two dynamic headers
    let mut b = pie(&good_dyn(), &[]);
    b[56..58].copy_from_slice(&4u16.to_le_bytes());
    let extra = {
        let mut h = vec![0u8; 56];
        h[0..4].copy_from_slice(&2u32.to_le_bytes());
        h
    };
    let at = 64 + 3 * 56;
    b.splice(at..at, extra);
    assert_eq!(parse(&b), Err(ElfError::Dynamic));
}

#[test]
fn a_static_pie_too_big_for_the_user_half_is_refused() {
    let phs = [load(PF_R | PF_X, 0x1000, 0x0, 0x800, MAX_PIE_SPAN + 4096)];
    let mut b = build(0x10, &phs, 0x2200);
    b[16..18].copy_from_slice(&3u16.to_le_bytes());
    b.resize(0x2100, 0);
    assert_eq!(parse(&b), Err(ElfError::SegmentOutsideUser));
}

#[test]
fn mutated_static_pies_never_panic_and_accepted_ones_are_safe_to_relocate() {
    // (the RELA form, and a packed table with a bitmap and a PT_GNU_RELRO: DL2)
    let bases = [
        good_pie(),
        pie_ex(
            &relr_dyn(2, 0),
            &[],
            &[0x2200, 0b101],
            &[(0x2200, 0x40), (0x2210, 0x10)],
            &[relro(0x2000, 0x1000)],
        ),
    ];
    for seed in 0..SEEDS * 10 {
        let mut rng = Rng::new(seed ^ 0x9e37_79b9);
        let mut b = bases[(seed % 2) as usize].clone();
        for _ in 0..1 + rng.below(6) {
            if b.is_empty() {
                break;
            }
            match rng.below(4) {
                0 => {
                    let i = rng.below(b.len().min(0x2200) as u64) as usize;
                    b[i] = rng.next() as u8;
                }
                1 => {
                    let i = rng.below(b.len() as u64) as usize;
                    b[i] ^= 1 << rng.below(8);
                }
                2 => b.truncate(rng.below(b.len() as u64 + 1) as usize),
                _ => {
                    let i = rng.below(b.len().saturating_sub(8).max(1) as u64) as usize;
                    if i + 8 <= b.len() {
                        b[i..i + 8].copy_from_slice(&rng.next().to_le_bytes());
                    }
                }
            }
        }
        let _ = abi_note(&b); // (AC1b)
        if let Ok(img) = parse(&b) {
            if img.pie {
                assert!(img.span <= MAX_PIE_SPAN + 4096, "seed {seed}: span");
                for s in &img.segments {
                    assert!(
                        s.vaddr + s.memsz <= img.span,
                        "seed {seed}: a segment outside the span"
                    );
                    assert!(!(s.perms.write && s.perms.exec), "seed {seed}: W+X");
                }
                // every relocation is a whole word in the file bytes of a writable segment, and RELRO is inside one
                for r in img.relocs.iter() {
                    assert!(
                        img.segments.iter().any(|s| s.perms.write
                            && r.offset >= s.vaddr
                            && r.offset + 8 <= s.vaddr + s.filesz),
                        "seed {seed}: a relocation outside the writable file bytes"
                    );
                    assert!(r.addend <= img.span, "seed {seed}: addend");
                }
                if let Some((a, z)) = img.relro {
                    assert!(
                        img.segments
                            .iter()
                            .any(|s| s.perms.write && s.vaddr <= a && z <= s.vaddr + s.memsz),
                        "seed {seed}: relro"
                    );
                }
            }
        }
    }
}

/// KLIM4 (OD407 (4)): Linux's rule for the header table, `e_phnum * e_phentsize` at most 64 KiB: 1,170 headers of 56 bytes, and not the old 16.
#[test]
fn a_1170_header_table_parses_and_1171_is_refused() {
    let table = |n: usize| {
        // the first is the code, the rest are page-sized segments of nothing, each in a page of its own
        let mut phs = vec![load(PF_R | PF_X, 0, 0x1_0000, 0, 0x10)];
        for i in 1..n {
            phs.push(load(PF_R, 0, 0x1_0000 + 0x1000 * i as u64, 0, 0x10));
        }
        build(0x1_0000, &phs, 0)
    };
    let img = parse(&table(1170)).unwrap();
    assert_eq!(img.segments.len(), 1170);
    assert_eq!(MAX_PHNUM, 1170);
    assert_eq!(parse(&table(1171)), Err(ElfError::TooManySegments));
}

/// KLIM4: no sum of `memsz` of its own (it was 64 MiB): a 1 GiB bss is an image like any other, and the quota refuses it at the segment's VMO.
#[test]
fn a_1_gib_bss_parses() {
    let phs = [
        load(PF_R | PF_X, 0x1000, 0x1_0000, 0x10, 0x10),
        load(PF_R | PF_W, 0x1000, 0x400_0000, 0, 1 << 30),
    ];
    let img = parse(&build(0x1_0000, &phs, 0x2000)).unwrap();
    assert_eq!(img.segments[1].memsz, 1 << 30);
}

/// KLIM4: a static-PIE's span is bounded by the arena an ANYWHERE mapping is placed in, not 128 MiB.
#[test]
fn a_pie_span_of_1_gib_parses() {
    let phs = [
        load(PF_R | PF_X, 0x1000, 0x0, 0x800, 0x800),
        load(PF_R | PF_W, 0x2000, 0x1000, 0, 1 << 30),
    ];
    let mut b = build(0x10, &phs, 0x2200);
    b[16..18].copy_from_slice(&3u16.to_le_bytes());
    b.resize(0x2100, 0);
    let img = parse(&b).unwrap();
    assert!(img.pie);
    assert_eq!(img.span, (1u64 << 30) + 0x1000);
    // the arena's own size is the most, not a byte more
    let phs = [load(PF_R | PF_X, 0x1000, 0x0, 0x800, MAX_PIE_SPAN)];
    let mut b = build(0x10, &phs, 0x2200);
    b[16..18].copy_from_slice(&3u16.to_le_bytes());
    b.resize(0x2100, 0);
    assert!(parse(&b).is_ok());
}

/// The relocations of a static-PIE are kept sorted by offset, and a segment's are found by a search (KLIM4: no pass over every relocation for every segment):
/// given out of order across the two segments, each lands in its own and in no other.
#[test]
fn relocations_are_sorted_and_each_lands_in_its_own_segment() {
    let relas = [
        (0x2210u64, 3u64, 0x30u64),
        (0x2300, 3, 0x10),
        (0x2200, 3, 0x20),
        (0x2308, 3, 0x40),
    ];
    let b = pie(&good_dyn_for(relas.len()), &relas);
    let img = parse(&b).unwrap();
    let offsets: Vec<u64> = img.relocs.iter().map(|r| r.offset).collect();
    assert_eq!(offsets, vec![0x2200, 0x2210, 0x2300, 0x2308]);
    let base = 0x1000_0000u64;
    for seg in &img.segments {
        let mut buf = b[seg.offset as usize..(seg.offset + seg.filesz) as usize].to_vec();
        img.relocate(seg, &mut buf, base);
        let word = |off: u64| {
            u64::from_le_bytes(buf[(off - seg.vaddr) as usize..][..8].try_into().unwrap())
        };
        if seg.vaddr == 0 {
            assert!(!img.relocs_in(seg), "none in the text");
        } else {
            assert_eq!((word(0x2200), word(0x2210)), (base + 0x20, base + 0x30));
            assert_eq!((word(0x2300), word(0x2308)), (base + 0x10, base + 0x40));
            assert!(img.relocs_in(seg));
        }
    }
    // a PIE with none: nothing to apply
    let none = parse(&pie(&[(DT_NULL, 0)], &[])).unwrap();
    assert!(none.segments.iter().all(|s| !none.relocs_in(s)));
}

fn good_dyn_for(n: usize) -> Vec<(u64, u64)> {
    vec![
        (DT_RELA, 0x2100),
        (DT_RELASZ, 24 * n as u64),
        (DT_RELAENT, 24),
        (DT_NULL, 0),
    ]
}

// ---- DL2: packed relocations (RELR), PT_GNU_RELRO, and relocations only where they belong ----

const DT_TEXTREL: u64 = 22;
const DT_RELRSZ: u64 = 35;
const DT_RELR: u64 = 36;
const DT_RELRENT: u64 = 37;
const PT_GNU_RELRO: u32 = 0x6474_e552;

fn relro(vaddr: u64, memsz: u64) -> Ph {
    Ph {
        kind: PT_GNU_RELRO,
        flags: PF_R,
        offset: vaddr,
        vaddr,
        filesz: memsz,
        memsz,
    }
}

/// The dynamic section of a PIE with a packed table of `n` entries at 0x2180 (and a RELA table of `rela` bytes at 0x2100, if any).
fn relr_dyn(n: usize, rela: u64) -> Vec<(u64, u64)> {
    let mut d = vec![
        (DT_RELR, 0x2180),
        (DT_RELRSZ, 8 * n as u64),
        (DT_RELRENT, 8),
    ];
    if rela > 0 {
        d.extend([(DT_RELA, 0x2100), (DT_RELASZ, rela), (DT_RELAENT, 24)]);
    }
    d.push((DT_NULL, 0));
    d
}

/// The standard RELR encoding of ascending word offsets (the generic definition: an address entry, then bitmaps of the 63 words after it), made independently
/// of the parser, for the tests that need many.
fn encode_relr(offsets: &[u64]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < offsets.len() {
        out.push(offsets[i]);
        let mut next = offsets[i] + 8;
        i += 1;
        loop {
            let mut bits = 0u64;
            let mut j = i;
            while j < offsets.len() && offsets[j] < next + 63 * 8 {
                assert_eq!((offsets[j] - next) % 8, 0);
                bits |= 1 << (1 + (offsets[j] - next) / 8);
                j += 1;
            }
            if j == i {
                break;
            }
            out.push(bits | 1);
            next += 63 * 8;
            i = j;
        }
    }
    out
}

fn relocs_of(img: &Image) -> Vec<(u64, u64)> {
    img.relocs.iter().map(|r| (r.offset, r.addend)).collect()
}

/// A hand-made RELR table: `0x2200` (the address entry, relocating that word), then a bitmap whose bits 1 and 3 name the words at 0x2208 and 0x2218
/// (bit k, from 1, is the word at 0x2208 + 8 * (k - 1)). The addends are the words' own contents.
#[test]
fn a_packed_table_decodes_to_the_relocations_the_rela_form_gives() {
    let words = [(0x2200u64, 0x40u64), (0x2208, 0x1000), (0x2218, 0x20)];
    let relr = [0x2200u64, 0b1011];
    let packed = pie_ex(&relr_dyn(relr.len(), 0), &[], &relr, &words, &[]);
    let rela = pie(
        &good_dyn_for(3),
        &[(0x2200, 3, 0x40), (0x2208, 3, 0x1000), (0x2218, 3, 0x20)],
    );
    let (a, b) = (parse(&packed).unwrap(), parse(&rela).unwrap());
    assert_eq!(
        relocs_of(&a),
        vec![(0x2200, 0x40), (0x2208, 0x1000), (0x2218, 0x20)]
    );
    assert_eq!(
        relocs_of(&a),
        relocs_of(&b),
        "the same list as the RELA form"
    );
    // and they relocate the same bytes
    let seg = a.segments[1];
    let bytes =
        |img: &Vec<u8>| img[seg.offset as usize..(seg.offset + seg.filesz) as usize].to_vec();
    let (mut x, mut y) = (bytes(&packed), bytes(&rela));
    a.relocate(&seg, &mut x, 0x10_0000);
    b.relocate(&seg, &mut y, 0x10_0000);
    // (the RELA image keeps its table where the packed one has its own: compare the words, not the tables)
    for off in [0x200usize, 0x208, 0x218] {
        assert_eq!(x[off..off + 8], y[off..off + 8]);
    }
    assert_eq!(
        u64::from_le_bytes(x[0x218..0x220].try_into().unwrap()),
        0x10_0020
    );
}

/// A table with several bitmaps and address entries (words more than 63 apart), made by the generic encoder, decodes to its offsets with the words as addends.
#[test]
fn a_packed_table_with_several_bitmaps_and_gaps_decodes_whole() {
    // (a data segment with 0xe00 bytes of file after the table: 448 words)
    let offs: Vec<u64> = [
        0u64, 1, 2, 4, 62, 63, 64, 125, 126, 127, 128, 200, 300, 301, 447,
    ]
    .iter()
    .map(|w| 0x2200 + 8 * w)
    .collect();
    let relr = encode_relr(&offs);
    assert!(relr.len() > 4, "several entries: {relr:x?}");
    assert!(relr.len() <= 16, "{relr:x?}");
    let words: Vec<(u64, u64)> = offs.iter().map(|&o| (o, (o & 0xfff) * 3)).collect();
    let b = pie_sized(
        &relr_dyn(relr.len(), 0),
        &[],
        &relr,
        &words,
        &[],
        0xe00 + 0x200,
    );
    let img = parse(&b).unwrap();
    assert_eq!(relocs_of(&img), words);
}

/// RELR and RELA together (a linker may emit both): one sorted list.
#[test]
fn a_rela_table_and_a_packed_table_are_merged_sorted() {
    let relr = [0x2210u64, 0b11];
    let mut d = relr_dyn(relr.len(), 24);
    d.retain(|e| e.0 != DT_RELASZ);
    d.insert(0, (DT_RELASZ, 24));
    let b = pie_ex(
        &d,
        &[(0x2200, 3, 0x50)],
        &relr,
        &[(0x2210, 0x60), (0x2218, 0x70)],
        &[],
    );
    assert_eq!(
        relocs_of(&parse(&b).unwrap()),
        vec![(0x2200, 0x50), (0x2210, 0x60), (0x2218, 0x70)]
    );
}

#[test]
fn every_packed_table_rule_has_a_rejection() {
    let ok_words = [(0x2200u64, 0x40u64), (0x2208, 0x50)];
    let bad = |dynamic: &[(u64, u64)], relr: &[u64], words: &[(u64, u64)], want: ElfError| {
        assert_eq!(parse(&pie_ex(dynamic, &[], relr, words, &[])), Err(want));
    };
    // (the accepted form first, so a rejection below is for its own reason)
    assert!(parse(&pie_ex(&relr_dyn(1, 0), &[], &[0x2200], &ok_words, &[])).is_ok());
    // a wrong entry size, a size that is not a whole number of entries, no size
    bad(
        &[
            (DT_RELR, 0x2180),
            (DT_RELRSZ, 8),
            (DT_RELRENT, 4),
            (DT_NULL, 0),
        ],
        &[0x2200],
        &ok_words,
        ElfError::Dynamic,
    );
    bad(
        &[
            (DT_RELR, 0x2180),
            (DT_RELRSZ, 12),
            (DT_RELRENT, 8),
            (DT_NULL, 0),
        ],
        &[0x2200],
        &ok_words,
        ElfError::Dynamic,
    );
    // the table outside the file bytes of every segment
    bad(
        &[
            (DT_RELR, 0x4000),
            (DT_RELRSZ, 8),
            (DT_RELRENT, 8),
            (DT_NULL, 0),
        ],
        &[0x2200],
        &ok_words,
        ElfError::Relocation,
    );
    bad(
        &[
            (DT_RELR, u64::MAX - 4),
            (DT_RELRSZ, 8),
            (DT_RELRENT, 8),
            (DT_NULL, 0),
        ],
        &[0x2200],
        &ok_words,
        ElfError::Relocation,
    );
    // a bitmap with no address before it
    bad(&relr_dyn(1, 0), &[0b11], &ok_words, ElfError::Relocation);
    // an address that is not word aligned, one outside the file bytes (the zero-filled tail, past the image, straddling the end)
    for off in [0x2202u64, 0x2400, 0x5000, 0x23fc, 0x4ffc, u64::MAX - 1] {
        bad(&relr_dyn(1, 0), &[off], &ok_words, ElfError::Relocation);
    }
    // a bitmap that reaches past the file bytes (the last word of the data's file bytes is at 0x23f8)
    bad(
        &relr_dyn(2, 0),
        &[0x23f0, 0b111],
        &ok_words,
        ElfError::Relocation,
    );
    // offsets must go up: the same word twice, or backwards (also what keeps a table from naming a word again and again)
    bad(
        &relr_dyn(2, 0),
        &[0x2208, 0x2200],
        &ok_words,
        ElfError::Relocation,
    );
    bad(
        &relr_dyn(2, 0),
        &[0x2200, 0x2200],
        &ok_words,
        ElfError::Relocation,
    );
}

/// The addend of a packed relocation is the word's own content, and it must point into the image like a RELA addend.
#[test]
fn a_packed_relocations_stored_addend_must_point_into_the_image() {
    let b = pie_ex(&relr_dyn(1, 0), &[], &[0x2200], &[(0x2200, 0x5001)], &[]);
    assert_eq!(parse(&b), Err(ElfError::Relocation));
    let b = pie_ex(&relr_dyn(1, 0), &[], &[0x2200], &[(0x2200, 0x5000)], &[]);
    assert!(parse(&b).is_ok());
}

/// PT_GNU_RELRO's range is recorded; it must lie inside one writable segment, and there is at most one.
#[test]
fn the_relro_range_is_recorded_and_checked() {
    let with = |r: &[Ph]| pie_ex(&good_dyn_for(1), &[(0x2200, 3, 0x40)], &[], &[], r);
    assert_eq!(parse(&with(&[])).unwrap().relro, None);
    let img = parse(&with(&[relro(0x2000, 0x1000)])).unwrap();
    assert_eq!(img.relro, Some((0x2000, 0x3000)));
    // in the read-only text, across two segments, past the memory of the writable one, empty at no place
    for r in [
        relro(0x0, 0x800),
        relro(0x1800, 0x1000),
        relro(0x2000, 0x3001),
        relro(0x5000, 0x1000),
    ] {
        assert_eq!(
            parse(&with(&[r])),
            Err(ElfError::Relro),
            "{:x?}",
            (r.vaddr, r.memsz)
        );
    }
    // two of them
    assert_eq!(
        parse(&with(&[relro(0x2000, 0x1000), relro(0x2000, 0x1000)])),
        Err(ElfError::Relro)
    );
    // an empty one is no range
    assert_eq!(parse(&with(&[relro(0x2000, 0)])).unwrap().relro, None);
    // a fixed image's is checked too (it has nothing to relocate, but the header must be sane)
    let phs = [
        load(PF_R | PF_X, 0x1000, 0x1_0000, 0x800, 0x800),
        load(PF_R | PF_W, 0x2000, 0x1_2000, 0x100, 0x3000),
        relro(0x1_0000, 0x800),
    ];
    let mut b = build(0x1_0010, &phs, 0x2200);
    b.resize(0x2100, 0xaa);
    assert_eq!(parse(&b), Err(ElfError::Relro));
}

/// The rule that makes `-z text` a permanent check: a relocation is allowed only on a word of a writable segment (the RELRO range is inside one): none in
/// a read-only segment, whichever table names it, and no `DT_TEXTREL`. (Mutation check of this test: let `check_relocations` take any segment again and
/// the text cases below are accepted.)
#[test]
fn a_relocation_in_a_read_only_segment_is_refused_and_so_is_text_relocation() {
    // RELA: in the text (link address 0x100: file 0x1100)
    for off in [0x0u64, 0x100, 0x7f8] {
        let b = pie(&good_dyn_for(1), &[(off, 3, 0x10)]);
        assert_eq!(parse(&b), Err(ElfError::Relocation), "RELA at {off:#x}");
        // RELR: the address entry, and a bitmap bit
        let b = pie_ex(&relr_dyn(1, 0), &[], &[off], &[(off, 0x10)], &[]);
        assert_eq!(parse(&b), Err(ElfError::Relocation), "RELR at {off:#x}");
    }
    // a bitmap bit that names a word past the data's file bytes (the address entry is the data's last word)
    let b = pie_ex(
        &relr_dyn(2, 0),
        &[],
        &[0x23f8, 0b11],
        &[(0x23f8, 0x10)],
        &[],
    );
    assert_eq!(
        parse(&b),
        Err(ElfError::Relocation),
        "a bit past the file bytes"
    );
    // the same words in the writable segment are fine
    assert!(parse(&pie(&good_dyn_for(1), &[(0x2200, 3, 0x10)])).is_ok());
    // DT_TEXTREL, with or without relocations
    for relas in [&[][..], &[(0x2200, 3, 0x10)][..]] {
        let mut d = good_dyn_for(relas.len());
        d.insert(0, (DT_TEXTREL, 0));
        assert_eq!(parse(&pie(&d, relas)), Err(ElfError::Dynamic));
    }
}

/// A word relocated twice has no one meaning.
#[test]
fn a_word_is_relocated_once() {
    let twice = pie(&good_dyn_for(2), &[(0x2200, 3, 0x10), (0x2200, 3, 0x20)]);
    assert_eq!(parse(&twice), Err(ElfError::Relocation));
    let mut d = relr_dyn(1, 24);
    d.retain(|e| e.0 != DT_RELASZ);
    d.insert(0, (DT_RELASZ, 24));
    let both = pie_ex(&d, &[(0x2200, 3, 0x10)], &[0x2200], &[(0x2200, 0x10)], &[]);
    assert_eq!(parse(&both), Err(ElfError::Relocation));
}

/// A segment inside the RELRO range is mapped read-only; one that is not, as its flags say.
#[test]
fn the_relro_range_is_mapped_read_only() {
    let all = pie_ex(
        &good_dyn_for(1),
        &[(0x2200, 3, 0x40)],
        &[],
        &[],
        &[relro(0x2000, 0x3000)],
    );
    let img = parse(&all).unwrap();
    assert!(
        !img.mapped_perms(&img.segments[1]).write,
        "the data segment is all RELRO"
    );
    assert!(img.mapped_perms(&img.segments[0]).exec);
    let part = pie_ex(
        &good_dyn_for(1),
        &[(0x2200, 3, 0x40)],
        &[],
        &[],
        &[relro(0x2000, 0x1000)],
    );
    let img = parse(&part).unwrap();
    assert!(
        img.mapped_perms(&img.segments[1]).write,
        "a segment only partly in RELRO stays writable"
    );
}

// ---- FA3: the parse allocates only through falloc's fallible calls; a refusal is `ElfError::NoMemory` and nothing else (the sweep) ----

#[global_allocator]
static ALLOC: failalloc::Failing = failalloc::Failing;

/// Refuse every allocation of `parse` in turn: it answers `ElfError::NoMemory` (never another error, never a partial image, never an abort: an infallible
/// allocation left in the parse would abort the test binary), and a parse that gets through (a refusal of an allocation it did not need) equals the baseline.
fn sweep_parse(bytes: Vec<u8>, points_at_least: usize) {
    let baseline = parse(&bytes).unwrap();
    let s = failalloc::sweep(
        || (),
        |_| {
            let img = parse(&bytes)?;
            assert_eq!(
                img, baseline,
                "a parse that was refused nothing differs from the baseline"
            );
            Ok::<(), ElfError>(())
        },
        |_| (),
        |n, _, _, e| {
            assert_eq!(
                *e,
                ElfError::NoMemory,
                "allocation {n}: a refusal is NoMemory"
            )
        },
    );
    assert!(
        s.points >= points_at_least,
        "{s:?}: the parse has fewer allocation points than it must"
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_refused_allocation_is_no_memory_in_a_fixed_image() {
    // (the window, the segment list, the ordering scratch)
    sweep_parse(good(), 3);
}

#[test]
fn a_refused_allocation_is_no_memory_in_a_static_pie_with_relocations() {
    // (and the relocation list, and the index of the segments' file ranges)
    sweep_parse(good_pie(), 5);
    // (a relocation table of 300 entries: the chunked list grows, and each growth is a point)
    let relas: Vec<(u64, u64, u64)> = (0..300u64).map(|i| (0x2200 + i * 8, 3, i)).collect();
    let dynamic = vec![
        (DT_RELA, 0x2100),
        (DT_RELASZ, relas.len() as u64 * 24),
        (DT_RELAENT, 24),
        (DT_NULL, 0),
    ];
    sweep_parse(
        pie_sized(&dynamic, &relas, &[], &[], &[], 0x2000 + 0x400),
        6,
    );
}

/// DL1 1B: what the spawner asks of a program's `PT_INTERP`, and nothing else of the image.
#[test]
fn the_interpreter_a_program_names_is_told() {
    let with = |name: &[u8], pie: bool, filesz: u64| {
        let phs = [
            load(PF_R | PF_X, 0x1000, 0, 0x800, 0x800),
            Ph {
                kind: 3,
                flags: PF_R,
                offset: 0x1000,
                vaddr: 0,
                filesz,
                memsz: filesz,
            },
        ];
        let mut b = build(0x10, &phs, 0x2000);
        if pie {
            b[16] = 3;
        }
        b[0x1000..0x1000 + name.len()].copy_from_slice(name);
        b
    };
    let ask = |b: &[u8]| interpreter_source(b, b"libos.so");
    assert_eq!(ask(&with(b"libos.so\0", true, 9)), Ok(Interpreter::Named));
    for (b, n) in [
        (&b"ld-musl\0\0"[..], 9),
        (b"libos.so!", 9),
        (b"libos.so\0", 8),
        (b"libos.so\0\0", 10),
    ] {
        assert_eq!(ask(&with(b, true, n)), Ok(Interpreter::Other), "{b:?} {n}");
    }
    // only a position-independent program has one
    assert_eq!(ask(&with(b"libos.so\0", false, 9)), Ok(Interpreter::Other));
    assert_eq!(ask(&good()), Ok(Interpreter::Static));
    // a name outside the file, and two of them
    let mut b = with(b"libos.so\0", true, 9);
    b[64 + 56 + 8..64 + 56 + 16].copy_from_slice(&(1u64 << 40).to_le_bytes());
    assert_eq!(ask(&b), Err(ElfError::Dynamic));
    let two = [
        Ph {
            kind: 3,
            flags: PF_R,
            offset: 0,
            vaddr: 0,
            filesz: 9,
            memsz: 9,
        },
        Ph {
            kind: 3,
            flags: PF_R,
            offset: 0,
            vaddr: 0,
            filesz: 9,
            memsz: 9,
        },
    ];
    let mut b = build(0x10, &two, 16);
    b[16] = 3;
    assert_eq!(ask(&b), Err(ElfError::Dynamic));
    assert_eq!(ask(b"\x7fEL"), Err(ElfError::TooShort));
}
