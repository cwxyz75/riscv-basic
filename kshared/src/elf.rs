//! The kernel's ELF loader front end: parse and *validate* a static RISC-V ELF64
//! executable into the segments to map (OD40). Pure and panic-free on any input: a
//! user program is hostile data. The policy is deliberately small:
//!
//! * `ET_EXEC` or `ET_DYN`, 64-bit little-endian, `EM_RISCV`, version 1; no interpreter. An `ET_EXEC` has no dynamic section. An `ET_DYN` is a
//!   **static-PIE** (HD2): link addresses start at 0, the image is placed at a base the loader chooses, and its dynamic section may hold only the
//!   `DT_RELA` family and the `DT_RELR` family (packed relative relocations, DL2: `DT_RELR`, `DT_RELRSZ`, `DT_RELRENT`), whose entries are all
//!   `R_RISCV_RELATIVE` (a RELR entry's addend is the word it names) and name 8-byte words inside the file bytes of **a writable segment** (and so inside
//!   the `PT_GNU_RELRO` range, which must lie in one): **the loader applies them** (`Image::relocate`) to its copy of the bytes before it maps them, so
//!   read-only data stays read-only and the program needs no startup code of its own (KERNEL-V1-SPEC amendment 2026-11-23, HD2 as tightened by DL2). A
//!   relocation of a read-only segment is refused, and so is `DT_TEXTREL`: the toolchain links with `-z text`, which fails a link that would need either.
//!   What a shared object that needs nothing says of itself is tolerated and not read (DL6, `libos.so`: `DT_SONAME`, `DT_SYMBOLIC`, `DT_VERSYM`, `DT_VERDEF`).
//!   No `DT_NEEDED`, no `DT_VERNEED`, no symbol relocations, no `DT_REL`/`DT_JMPREL`. `PT_GNU_RELRO` is recorded (`Image::relro`) and must be one range inside one writable segment.
//! * only `PT_LOAD` segments produce mappings; `PT_GNU_STACK` may not ask for an
//!   executable stack; other program headers are ignored.
//! * a segment must lie inside the user half, inside the file, with
//!   `filesz <= memsz`, and `vaddr` congruent to `offset` modulo the page size.
//! * permissions come from the segment flags: read is always granted, write and execute
//!   as flagged, **never both** (INVARIANTS M2).
//! * segments may not share a page (they would have to agree on permissions), and the
//!   entry point must lie in an executable segment.

use crate::perms::Perms;
use abi::user::{BASE, TOP};
use falloc::chunkvec::ChunkVec;
use falloc::fvec::FVec;
use falloc::NoMemory;

/// The page size the image's segments are laid out in (`kcore::frame::PAGE_SIZE`, which asserts at compile time that it is this one).
pub const PAGE_SIZE: u64 = 4096;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_GNU_STACK: u32 = 0x6474_e551;
const PT_GNU_RELRO: u32 = 0x6474_e552;
const PF_X: u32 = 1;
const PF_W: u32 = 2;

const EHDR: usize = 64;
const PHDR: usize = 56;
/// The most bytes of program header table accepted: Linux's rule (`load_elf_phdrs`: `e_phnum * e_phentsize` at most 64 KiB), the only bound on the number
/// of segments (KLIM4, OD407 (4)).
pub const MAX_PHDR_TABLE_BYTES: u64 = 64 * 1024;
/// Most program headers accepted: what [`MAX_PHDR_TABLE_BYTES`] holds of the one size an ELF64 header has (1,170).
pub const MAX_PHNUM: usize = (MAX_PHDR_TABLE_BYTES / PHDR as u64) as usize;

/// Where an image's bytes are: a slice in memory, or (in `rt::spawn`) a VMO read piece by piece. The parser and the note reader ask for a few bytes at a time
/// and keep none, so an image of any size is looked into with a window of 4 KiB (KLIM4).
pub trait Source {
    /// The image's length in bytes.
    fn len(&self) -> u64;
    /// Whether the image has no bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Fill `buf` with the bytes at `offset`; `false` if they are not all inside the image or cannot be read.
    fn read(&self, offset: u64, buf: &mut [u8]) -> bool;
    /// The memory a loader may **map** the image from instead of copying it (DL4). `Some` only where nobody can write those bytes, ever: a loader takes the
    /// answer as that promise. The default is a source that is only read.
    fn backing(&self) -> Option<Backing> {
        None
    }
    /// The handle the image is read through and where it is in it, if a handle holds it (a VMO or a File): what a loader of a **dynamic** program gives
    /// its interpreter (DL1). An image in memory alone has none.
    fn origin(&self) -> Option<Origin> {
        None
    }
}

/// [`Source::origin`]: the `len` bytes from `offset` of what `vmo` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Origin {
    pub vmo: u64,
    pub offset: u64,
    pub len: u64,
}

/// What a program's `PT_INTERP` says ([`interpreter_source`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interpreter {
    /// None: a static program.
    Static,
    /// The name asked about.
    Named,
    /// Another name, or a program that is not position-independent: nothing runs it.
    Other,
}

/// An image in memory it can be mapped from ([`Source::backing`]): memory nobody can write, ever, or (`held`) a file whose server lets nobody write it while
/// it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backing {
    /// The VMO handle.
    pub vmo: u64,
    /// Where the image's first byte is in it.
    pub at: u64,
    /// Whether the handle lets a mapping execute.
    pub exec: bool,
    /// The bytes stay as they are only while something maps them to execute: a File of the file protocol's exec form (OD426: its server refuses a
    /// writer while anything holds the file so). A loader maps nothing from one unless it maps the program's text from it.
    pub held: bool,
}

impl Source for [u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> bool {
        let Ok(at) = usize::try_from(offset) else {
            return false;
        };
        match self.get(at..).and_then(|b| b.get(..buf.len())) {
            Some(b) => {
                buf.copy_from_slice(b);
                true
            }
            None => false,
        }
    }
}

/// The bytes of the window the readers keep: one read of the source at a time.
const WINDOW: usize = 4096;

/// A reader over a [`Source`] that fetches `WINDOW` bytes at a time, so that the sequential reads of a header table, a dynamic section, a relocation table or a
/// note segment cost one read of the source for every 4 KiB, not one for every entry.
struct Reader<'a, S: Source + ?Sized> {
    src: &'a S,
    buf: FVec<u8>,
    start: u64,
    have: usize,
}

impl<'a, S: Source + ?Sized> Reader<'a, S> {
    fn new(src: &'a S) -> Result<Reader<'a, S>, ElfError> {
        let mut buf = FVec::try_with_capacity(WINDOW)?;
        buf.try_extend(core::iter::repeat_n(0u8, WINDOW))?;
        Ok(Reader {
            src,
            buf,
            start: 0,
            have: 0,
        })
    }

    /// The `n` (at most `WINDOW`) bytes at `offset`, or `None` if they are not all inside the image.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    // INVARIANT: `have` is at most the buffer's length and `offset >= start` is checked before the difference; `n <= WINDOW` is checked, so the slices are inside the buffer
    fn at(&mut self, offset: u64, n: usize) -> Option<&[u8]> {
        if n > WINDOW {
            return None;
        }
        let end = offset.checked_add(n as u64)?;
        if end > self.src.len() {
            return None;
        }
        let inside = offset >= self.start && end <= self.start + self.have as u64;
        if !inside {
            let take = (self.src.len() - offset).min(WINDOW as u64) as usize;
            if !self.src.read(offset, &mut self.buf[..take]) {
                self.have = 0;
                return None;
            }
            self.start = offset;
            self.have = take;
        }
        let from = (offset - self.start) as usize;
        self.buf.get(from..from + n)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    TooShort,
    BadMagic,
    NotElf64,
    NotLittleEndian,
    BadType,
    BadMachine,
    BadVersion,
    BadProgramHeaders,
    TooManySegments,
    Dynamic,
    /// A static-PIE's relocation table is malformed, or holds a relocation that is not `R_RISCV_RELATIVE` on a word inside a segment's file bytes.
    Relocation,
    /// A `PT_GNU_RELRO` that is not one range inside one writable segment (or a second one).
    Relro,
    ExecStack,
    SegmentOutsideFile,
    SegmentOutsideUser,
    SegmentMisaligned,
    BadSegmentSize,
    WriteExec,
    Overlap,
    /// A segment would overlap the stack the kernel maps for the process.
    OverlapsStack,
    /// Kept for callers that name it: no size of its own is refused any more (KLIM4): an image the job's quota cannot hold fails where its memory is made.
    TooBig,
    EntryNotExecutable,
    NoLoadSegments,
    /// The parse could not get the memory it needs (the window it reads through, the segments, the relocations): nothing was kept.
    NoMemory,
}

impl From<NoMemory> for ElfError {
    fn from(_: NoMemory) -> ElfError {
        ElfError::NoMemory
    }
}

/// One segment to map: `memsz` bytes at `vaddr`, the first `filesz` of which come from
/// the file at `offset` (the rest is zero).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub vaddr: u64,
    pub memsz: u64,
    pub filesz: u64,
    pub offset: u64,
    /// The mapping's permissions, with the user bit set.
    pub perms: Perms,
}

impl Segment {
    /// The pages this segment occupies, as `first..end` page numbers.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: vaddr and memsz were checked against the user limit when the segment was parsed
    pub fn pages(&self) -> (u64, u64) {
        (
            self.vaddr / PAGE_SIZE,
            (self.vaddr + self.memsz).div_ceil(PAGE_SIZE),
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Image {
    pub entry: u64,
    pub segments: FVec<Segment>,
    /// A static-PIE (`ET_DYN`): `entry` and the segments' `vaddr` are offsets from a base the loader chooses.
    pub pie: bool,
    /// For a static-PIE, the bytes from the base to the end of its last segment, rounded up to a page (what one reservation must cover); 0 for `ET_EXEC`.
    pub span: u64,
    /// `PT_GNU_RELRO`'s range as link addresses, `(start, end)`: inside one writable segment (checked); the part that is read-only once the relocations are applied.
    pub relro: Option<(u64, u64)>,
    /// For a static-PIE, its `R_RISCV_RELATIVE` relocations (checked: each word lies inside one writable segment's file bytes), **sorted by offset**.
    pub relocs: ChunkVec<Reloc>, // (one per pointer in the image: in blocks of at most the stated order, OD227 point 7)
}

/// One `R_RISCV_RELATIVE` relocation: the 8-byte word at link address `offset` becomes `base + addend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reloc {
    pub offset: u64,
    pub addend: u64,
}

impl Image {
    /// The permissions a loader maps `seg` with: `seg.perms`, but **read-only when the segment lies wholly inside the `PT_GNU_RELRO` range** (DL2): the
    /// relocations were written through the segment's VMO before it is mapped, so the relocated pointers, the GOT and the dynamic section are read-only at run
    /// time, as RELRO says.
    pub fn mapped_perms(&self, seg: &Segment) -> Perms {
        let mut p = seg.perms;
        if let Some((start, end)) = self.relro {
            if start <= seg.vaddr && seg.vaddr.saturating_add(seg.memsz) <= end {
                p.write = false;
            }
        }
        p
    }

    /// Does any relocation fall in segment `seg`'s file bytes (a search, not a pass)?
    pub fn relocs_in(&self, seg: &Segment) -> bool {
        let from = self.relocs.partition_point(|r| r.offset < seg.vaddr);
        self.relocs
            .get(from)
            .is_some_and(|r| r.offset < seg.vaddr.saturating_add(seg.filesz))
    }

    /// Apply the relocations that fall in segment `seg`'s file bytes to `buf`, a copy of those `seg.filesz` bytes, for an image placed at `base`. The relocations
    /// are sorted by offset, so the segment's are found by a search and walked, and the work over all the segments of an image is its relocations' and a search for
    /// each segment, never a pass over every relocation for every segment.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: `parse` checked every word (8 bytes, offset..offset+8) to lie inside one segment's `vaddr..vaddr + filesz`; the slice is checked to be that long
    pub fn relocate(&self, seg: &Segment, buf: &mut [u8], base: u64) {
        if buf.len() as u64 != seg.filesz {
            return;
        }
        let from = self.relocs.partition_point(|r| r.offset < seg.vaddr);
        for r in self.relocs.iter_range(from, self.relocs.len()) {
            if r.offset >= seg.vaddr + seg.filesz {
                break;
            }
            if r.offset + 8 <= seg.vaddr + seg.filesz {
                let at = (r.offset - seg.vaddr) as usize;
                buf[at..at + 8].copy_from_slice(&base.wrapping_add(r.addend).to_le_bytes());
            }
        }
    }
}

const DT_NULL: u64 = 0;
const DT_SONAME: u64 = 14;
const DT_SYMBOLIC: u64 = 16;
const DT_VERSYM: u64 = 0x6fff_fff0;
const DT_VERDEF: u64 = 0x6fff_fffc;
const DT_VERDEFNUM: u64 = 0x6fff_fffd;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_RELAENT: u64 = 9;
const DT_STRSZ: u64 = 10;
const DT_SYMENT: u64 = 11;
const DT_DEBUG: u64 = 21;
const DT_FLAGS: u64 = 30;
const DT_GNU_HASH: u64 = 0x6fff_fef5;
const DT_FLAGS_1: u64 = 0x6fff_fffb;
const DT_RELACOUNT: u64 = 0x6fff_fff9;
const DT_RELRSZ: u64 = 35;
const DT_RELR: u64 = 36;
const DT_RELRENT: u64 = 37;
const R_RISCV_RELATIVE: u64 = 3;
/// Most bytes a static-PIE may span: what an ANYWHERE mapping can be placed in, the map arena (`MAP_ARENA_BASE` to `STACK_ARENA_BASE`, KLIM4): a larger one
/// could never be given a place.
pub const MAX_PIE_SPAN: u64 = abi::user::STACK_ARENA_BASE - abi::user::MAP_ARENA_BASE;

#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: every caller checked `at + 2 <= b.len()` (the header and table sizes were checked against the file length first)
fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: every caller checked `at + 4 <= b.len()` first
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: every caller checked `at + 8 <= b.len()` first
fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// Parse an ELF image held in memory (see [`parse_source`]).
pub fn parse(bytes: &[u8]) -> Result<Image, ElfError> {
    parse_source(bytes)
}

/// The header of an ELF64 file: (`pie`, entry, program header offset, program header count), the checks of the fields before the table.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: phnum is a u16 and the table's size was checked against 64 KiB first; `bytes` is the 64-byte header (`r.at(0, EHDR)` was `Some`), every index in it is below 64
fn parse_header<S: Source + ?Sized>(
    r: &mut Reader<'_, S>,
) -> Result<(bool, u64, u64, usize), ElfError> {
    let mut h = [0u8; EHDR];
    match r.at(0, EHDR) {
        Some(b) => h.copy_from_slice(b),
        None => return Err(ElfError::TooShort),
    }
    let bytes = &h[..];
    if &bytes[..4] != b"\x7fELF" {
        return Err(ElfError::BadMagic);
    }
    if bytes[4] != 2 {
        return Err(ElfError::NotElf64);
    }
    if bytes[5] != 1 {
        return Err(ElfError::NotLittleEndian);
    }
    let pie = match u16_at(bytes, 16) {
        2 => false, // ET_EXEC
        3 => true,  // ET_DYN: a static-PIE
        _ => return Err(ElfError::BadType),
    };
    if u16_at(bytes, 18) != 243 {
        return Err(ElfError::BadMachine); // EM_RISCV
    }
    if u32_at(bytes, 20) != 1 || bytes[6] != 1 {
        return Err(ElfError::BadVersion);
    }
    let entry = u64_at(bytes, 24);
    let phoff = u64_at(bytes, 32);
    let phentsize = u16_at(bytes, 54) as usize;
    let phnum = u16_at(bytes, 56) as usize;
    if phentsize != PHDR {
        return Err(ElfError::BadProgramHeaders);
    }
    // (Linux's rule, `load_elf_phdrs`: the table is at most 64 KiB)
    if (phnum as u64) * (PHDR as u64) > MAX_PHDR_TABLE_BYTES {
        return Err(ElfError::TooManySegments);
    }
    (phnum as u64)
        .checked_mul(PHDR as u64)
        .and_then(|n| n.checked_add(phoff))
        .filter(|&e| e <= r.src.len())
        .ok_or(ElfError::BadProgramHeaders)?;
    Ok((pie, entry, phoff, phnum))
}

/// Whether the image `r` reads is position-independent, and its `PT_INTERP`'s (file offset, size) if it has one.
#[inline(never)]
fn interp_header<S: Source + ?Sized>(
    r: &mut Reader<'_, S>,
) -> Result<(bool, Option<(u64, u64)>), ElfError> {
    let (pie, _, phoff, phnum) = parse_header(r)?;
    let mut found: Option<(u64, u64)> = None;
    for i in 0..phnum {
        let at = phoff.saturating_add((i as u64).saturating_mul(PHDR as u64));
        let Some(ph) = r.at(at, PHDR) else {
            return Err(ElfError::BadProgramHeaders);
        };
        if ph.get(..4).and_then(le32) == Some(PT_INTERP) {
            let (offset, filesz) = (ph.get(8..).and_then(le64), ph.get(32..).and_then(le64));
            let (Some(offset), Some(filesz)) = (offset, filesz) else {
                return Err(ElfError::BadProgramHeaders);
            };
            if found.replace((offset, filesz)).is_some() {
                return Err(ElfError::Dynamic);
            }
        }
    }
    Ok((pie, found))
}

/// Which interpreter the program `src` holds names (DL1): `name` (followed by its NUL), another, or none. Only the header, the program header table and
/// the name are read: the rest of a dynamic program is its interpreter's to check, and [`parse_source`] refuses one. Two `PT_INTERP`s, or a name outside
/// the file, are [`ElfError::Dynamic`].
pub fn interpreter_source<S: Source + ?Sized>(
    src: &S,
    name: &[u8],
) -> Result<Interpreter, ElfError> {
    let mut r = Reader::new(src)?;
    let (pie, found) = interp_header(&mut r)?;
    let Some((offset, filesz)) = found else {
        return Ok(Interpreter::Static);
    };
    let with_nul = name.len().saturating_add(1);
    if !pie || filesz != with_nul as u64 {
        return Ok(Interpreter::Other);
    }
    let Some(bytes) = r.at(offset, with_nul) else {
        return Err(ElfError::Dynamic);
    };
    Ok(match bytes.split_last() {
        Some((0, named)) if named == name => Interpreter::Named,
        _ => Interpreter::Other,
    })
}

/// Parse and validate the ELF image `src` holds. Reads the header, the program header table (at most 64 KiB), a static-PIE's dynamic section and relocation
/// table, a window of 4 KiB at a time; the segments' bytes are never read. The work is linear in the table sizes, with sorts where an order is needed (no pass
/// over every segment for every segment or relocation).
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: the file is hostile data: the header length (64 bytes) and every program header's range were checked against the file length before these reads, with checked_add on the offsets
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the boot loader's images and the system library, read at boot)
pub fn parse_source<S: Source + ?Sized>(src: &S) -> Result<Image, ElfError> {
    let mut r = Reader::new(src)?;
    let (pie, entry, phoff, phnum) = parse_header(&mut r)?;
    let len = src.len();
    let mut segments: FVec<Segment> = FVec::new();
    let mut total: u64 = 0;
    let mut dynamic: Option<(u64, u64)> = None; // (file offset, filesz) of a static-PIE's PT_DYNAMIC
    let mut relro: Option<(u64, u64)> = None; // PT_GNU_RELRO's (vaddr, vaddr + memsz)
    for i in 0..phnum {
        let mut ph = [0u8; PHDR];
        match r.at(phoff + (i * PHDR) as u64, PHDR) {
            Some(b) => ph.copy_from_slice(b),
            None => return Err(ElfError::BadProgramHeaders),
        }
        let (bytes, at) = (&ph[..], 0usize);
        let (kind, flags) = (u32_at(bytes, at), u32_at(bytes, at + 4));
        match kind {
            PT_INTERP => return Err(ElfError::Dynamic),
            PT_DYNAMIC => {
                if !pie || dynamic.is_some() {
                    return Err(ElfError::Dynamic);
                }
                let (offset, filesz) = (u64_at(bytes, at + 8), u64_at(bytes, at + 32));
                dynamic = Some((offset, filesz));
            }
            PT_GNU_STACK => {
                if flags & PF_X != 0 {
                    return Err(ElfError::ExecStack);
                }
            }
            PT_GNU_RELRO => {
                let (vaddr, memsz) = (u64_at(bytes, at + 16), u64_at(bytes, at + 40));
                if memsz == 0 {
                    continue; // (no range)
                }
                let end = vaddr.checked_add(memsz).ok_or(ElfError::Relro)?;
                if relro.replace((vaddr, end)).is_some() {
                    return Err(ElfError::Relro);
                }
            }
            PT_LOAD => {
                let (offset, vaddr) = (u64_at(bytes, at + 8), u64_at(bytes, at + 16));
                let (filesz, memsz) = (u64_at(bytes, at + 32), u64_at(bytes, at + 40));
                if memsz == 0 {
                    continue;
                }
                if filesz > memsz {
                    return Err(ElfError::BadSegmentSize);
                }
                let end = vaddr
                    .checked_add(memsz)
                    .ok_or(ElfError::SegmentOutsideUser)?;
                if pie {
                    // (offsets from the base: the span is what must fit the map arena an ANYWHERE reservation is placed in; the stack is the loader's to avoid)
                    if end > MAX_PIE_SPAN {
                        return Err(ElfError::SegmentOutsideUser);
                    }
                } else {
                    if vaddr < BASE || end > TOP {
                        return Err(ElfError::SegmentOutsideUser);
                    }
                    // The stack (and its guard page below) belongs to the kernel's process setup.
                    let stack_lo =
                        abi::user::STACK_TOP - (abi::user::STACK_RESERVE_PAGES + 1) * PAGE_SIZE;
                    if vaddr < abi::user::STACK_TOP && end > stack_lo {
                        return Err(ElfError::OverlapsStack);
                    }
                }
                let file_end = offset
                    .checked_add(filesz)
                    .ok_or(ElfError::SegmentOutsideFile)?;
                if file_end > len {
                    return Err(ElfError::SegmentOutsideFile);
                }
                if vaddr % PAGE_SIZE != offset % PAGE_SIZE {
                    return Err(ElfError::SegmentMisaligned);
                }
                let (w, x) = (flags & PF_W != 0, flags & PF_X != 0);
                if w && x {
                    return Err(ElfError::WriteExec);
                }
                // (no size of its own: the sum of the segments' memory is checked against the user half, and the job's quota refuses what it cannot hold)
                total = total
                    .checked_add(memsz)
                    .filter(|&t| t <= TOP)
                    .ok_or(ElfError::SegmentOutsideUser)?;
                let perms = Perms {
                    read: true,
                    write: w,
                    exec: x,
                    user: true,
                };
                segments.try_push(Segment {
                    vaddr,
                    memsz,
                    filesz,
                    offset,
                    perms,
                })?;
            }
            _ => {}
        }
    }
    if segments.is_empty() {
        return Err(ElfError::NoLoadSegments);
    }
    // (sorted by first page, a neighbour check: no two segments share a page; not a pass over every pair)
    let mut reached = 0u64;
    let mut order: FVec<usize> = FVec::try_collect(0..segments.len())?;
    order.sort_unstable_by_key(|&i| segments[i].pages().0);
    for &i in &order {
        let (a0, a1) = segments[i].pages();
        if a0 < reached {
            return Err(ElfError::Overlap);
        }
        reached = a1;
    }
    if !segments
        .iter()
        .any(|s| s.perms.exec && s.vaddr <= entry && entry < s.vaddr + s.memsz)
    {
        return Err(ElfError::EntryNotExecutable);
    }
    // PT_GNU_RELRO is what the loader will make read-only once the relocations are in: it must be part of one writable segment's memory
    if let Some((start, end)) = relro {
        if !segments
            .iter()
            .any(|s| s.perms.write && s.vaddr <= start && end <= s.vaddr.saturating_add(s.memsz))
        {
            return Err(ElfError::Relro);
        }
    }
    let span = if pie {
        segments
            .iter()
            .map(|s| s.vaddr.saturating_add(s.memsz))
            .max()
            .unwrap_or(0)
            .next_multiple_of(PAGE_SIZE)
    } else {
        0
    };
    let relocs = match dynamic {
        Some((doff, dsz)) => check_relocations(&mut r, &sorted_index(&segments)?, doff, dsz, span)?,
        None => ChunkVec::new(),
    };
    Ok(Image {
        entry,
        segments,
        pie,
        span,
        relro,
        relocs,
    })
}

/// One segment's file bytes: `vaddr..file_end` (a link address range; `file_end` is `vaddr + filesz`), the file `offset` they start at and whether the segment is writable.
type FileRange = (u64, u64, u64, bool);

/// The segments' file ranges, sorted by `vaddr` (no two segments share a page, so no two ranges overlap): where a word or a table at a link address lies in
/// some segment's file bytes is one binary search.
fn sorted_index(segments: &[Segment]) -> Result<FVec<FileRange>, ElfError> {
    let mut v: FVec<FileRange> = FVec::try_collect(segments.iter().map(|s| {
        (
            s.vaddr,
            s.vaddr.saturating_add(s.filesz),
            s.offset,
            s.perms.write,
        )
    }))?;
    v.sort_unstable();
    Ok(v)
}

/// The segment (from `sorted_index`) whose file bytes hold `[at, end)`: `(vaddr, offset, writable)` of it.
fn file_bytes_holding(index: &[FileRange], at: u64, end: u64) -> Option<(u64, u64, bool)> {
    let after = index.partition_point(|&(v, _, _, _)| v <= at);
    let &(vaddr, file_end, offset, write) = after.checked_sub(1).and_then(|i| index.get(i))?;
    (end <= file_end).then_some((vaddr, offset, write))
}

/// The word of a relocation at link address `at`: where it is in the file, if it is an 8-byte aligned word inside the file bytes of a **writable** segment
/// (DL2: a read-only segment holds no relocation; the toolchain's `-z text` makes sure none is needed there). `PT_GNU_RELRO` is inside a writable segment, so
/// its range is covered.
fn relocatable_word(index: &[FileRange], at: u64) -> Option<u64> {
    let end = at.checked_add(8)?;
    let (vaddr, offset, write) = file_bytes_holding(index, at, end)?;
    (at.is_multiple_of(8) && write).then(|| offset.saturating_add(at.saturating_sub(vaddr)))
}

/// A static-PIE's dynamic section and relocation tables (see the module comment): only the allowed tags, tables inside a loaded segment's file bytes, every
/// entry an `R_RISCV_RELATIVE` (symbol 0) on an 8-byte word inside a writable segment. The packed table (`DT_RELR`) is decoded into the same list, its
/// addends read from the words themselves.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: every range is checked against the file length with checked_add before the reads; the loop counts below the table's checked size
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (as `parse`)
fn check_relocations<S: Source + ?Sized>(
    r: &mut Reader<'_, S>,
    index: &[FileRange],
    doff: u64,
    dsz: u64,
    span: u64,
) -> Result<ChunkVec<Reloc>, ElfError> {
    let end = doff.checked_add(dsz).ok_or(ElfError::Dynamic)?;
    if end > r.src.len() || !dsz.is_multiple_of(16) {
        return Err(ElfError::Dynamic);
    }
    let (mut rela, mut relasz, mut relaent) = (None::<u64>, 0u64, 24u64);
    let (mut relr, mut relrsz, mut relrent) = (None::<u64>, 0u64, 8u64);
    let mut terminated = false;
    for i in 0..dsz / 16 {
        let mut e = [0u8; 16];
        match r.at(doff + i * 16, 16) {
            Some(b) => e.copy_from_slice(b),
            None => return Err(ElfError::Dynamic),
        }
        let (tag, val) = (u64_at(&e, 0), u64_at(&e, 8));
        match tag {
            DT_NULL => {
                terminated = true;
                break;
            }
            DT_RELA => rela = Some(val),
            DT_RELASZ => relasz = val,
            DT_RELAENT => relaent = val,
            DT_RELR => relr = Some(val),
            DT_RELRSZ => relrsz = val,
            DT_RELRENT => relrent = val,
            // (tolerated and ignored: a static link may leave an empty symbol table and its hash, the flags, the count of relative relocations and an empty
            // `DT_DEBUG`; `DT_TEXTREL` is not among them: it says the loader must write into read-only segments, which it does not do)
            // (DL6: nor does anything a shared object that needs nothing says of itself: its name, that it binds its own symbols, and the versions it
            // defines. The versions it would need from another object, `DT_VERNEED`, are not among them)
            DT_HASH | DT_GNU_HASH | DT_STRTAB | DT_SYMTAB | DT_STRSZ | DT_SYMENT | DT_FLAGS
            | DT_FLAGS_1 | DT_RELACOUNT | DT_DEBUG | DT_SONAME | DT_SYMBOLIC | DT_VERSYM
            | DT_VERDEF | DT_VERDEFNUM => {}
            _ => return Err(ElfError::Dynamic),
        }
    }
    if !terminated
        || relaent != 24
        || !relasz.is_multiple_of(24)
        || relrent != 8
        || !relrsz.is_multiple_of(8)
    {
        return Err(ElfError::Dynamic);
    }
    let mut out = ChunkVec::new();
    // The packed table first: its relocations are made with a placeholder addend, which is filled from the words themselves in one ascending pass (the table
    // and the words are read in turn, and a window of the source holds one place at a time).
    if let Some(table) = relr.filter(|_| relrsz > 0) {
        let at0 = table_in_file(index, table, relrsz)?;
        let mut next = 0u64; // the word a bitmap's first bit is about
        let mut last: Option<u64> = None; // the last word named: they go up, so no word is named twice and the list is as long as the words
        let mut have_address = false;
        let limit = r.src.len() / 8;
        for i in 0..relrsz / 8 {
            let mut e = [0u8; 8];
            match r.at(at0 + i * 8, 8) {
                Some(b) => e.copy_from_slice(b),
                None => return Err(ElfError::Relocation),
            }
            let entry = u64_at(&e, 0);
            if entry & 1 == 0 {
                // an address: that word, and the bitmaps that follow are about the words after it
                have_address = true;
                next = entry.checked_add(8).ok_or(ElfError::Relocation)?;
                push_packed(&mut out, &mut last, index, limit, entry)?;
            } else if have_address {
                // a bitmap: bit k (from 1) is the word `next + 8 * (k - 1)`; the next bitmap is about the 63 words after these
                let (mut word, mut bits) = (next, entry >> 1);
                next = next.checked_add(63 * 8).ok_or(ElfError::Relocation)?;
                while bits != 0 {
                    if bits & 1 == 1 {
                        push_packed(&mut out, &mut last, index, limit, word)?;
                    }
                    bits >>= 1;
                    word = word.checked_add(8).ok_or(ElfError::Relocation)?;
                }
            } else {
                return Err(ElfError::Relocation); // (a bitmap with no address before it)
            }
        }
        // the addends: each word's own content (the words are in file bytes of a writable segment: checked above)
        for rel in out.iter_mut() {
            let at = relocatable_word(index, rel.offset).ok_or(ElfError::Relocation)?;
            let Some(w) = r.at(at, 8) else {
                return Err(ElfError::Relocation);
            };
            rel.addend = u64_at(w, 0);
            if rel.addend > span {
                return Err(ElfError::Relocation);
            }
        }
    }
    if let Some(table) = rela.filter(|_| relasz > 0) {
        let at0 = table_in_file(index, table, relasz)?;
        for i in 0..relasz / 24 {
            let mut e = [0u8; 24];
            match r.at(at0 + i * 24, 24) {
                Some(b) => e.copy_from_slice(b),
                None => return Err(ElfError::Relocation),
            }
            let (r_off, info, addend) = (u64_at(&e, 0), u64_at(&e, 8), u64_at(&e, 16));
            if info != R_RISCV_RELATIVE {
                return Err(ElfError::Relocation); // (type 3 in the low word, symbol 0 in the high)
            }
            // (the word must be copied from the file, so that the loader can patch its copy, and be in a writable segment; the target must be inside the image)
            if relocatable_word(index, r_off).is_none() || addend > span {
                return Err(ElfError::Relocation);
            }
            // (a table too big for the caller's memory is a refusal, `NoMemory`, not an abort: the table is client data of any size)
            out.try_push(Reloc {
                offset: r_off,
                addend,
            })?;
        }
    }
    sort_relocs(&mut out);
    // (a word relocated twice, by RELA twice or by both tables, has no one meaning)
    if out
        .iter()
        .zip(out.iter().skip(1))
        .any(|(a, b)| a.offset == b.offset)
    {
        return Err(ElfError::Relocation);
    }
    Ok(out)
}

/// One word of the packed table: it must be a relocatable word (in a writable segment) and above the last (so no word is named twice, and the list is no longer
/// than the words); its addend is read afterwards.
fn push_packed(
    out: &mut ChunkVec<Reloc>,
    last: &mut Option<u64>,
    index: &[FileRange],
    limit: u64,
    word: u64,
) -> Result<(), ElfError> {
    // (the list is no longer than the file has words: segments may name the same bytes of the file at several addresses, and 8 bytes of table name 63 words
    // in each, so the ascending rule alone would let a small image stand for a very long list)
    if last.is_some_and(|l| word <= l)
        || relocatable_word(index, word).is_none()
        || out.len() as u64 >= limit
    {
        return Err(ElfError::Relocation);
    }
    // (a table too big for the caller's memory is a refusal, `NoMemory`, not an abort: the table is client data of any size)
    out.try_push(Reloc {
        offset: word,
        addend: 0,
    })?;
    *last = Some(word);
    Ok(())
}

/// Where a relocation table of `size` bytes at link address `table` starts in the file: it lies in the file bytes of one loaded segment, whichever its
/// permissions (the table is read, never written).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the segment's file range was checked against the file's length when it was parsed, and `table` is inside it
fn table_in_file(index: &[FileRange], table: u64, size: u64) -> Result<u64, ElfError> {
    let end = table.checked_add(size).ok_or(ElfError::Relocation)?;
    let (seg_vaddr, seg_offset, _) =
        file_bytes_holding(index, table, end).ok_or(ElfError::Relocation)?;
    Ok(seg_offset + (table - seg_vaddr))
}

/// Sort the relocations by offset, in place (a heapsort over the vector's own `get` and `swap`: no memory of its own, and no more than `n log n` steps).
fn sort_relocs(v: &mut ChunkVec<Reloc>) {
    // (a list from `DT_RELR` alone, which is what our programs have, is already in order, and a heapsort of an ordered list moves every
    // element: a fifth of a program's start in the launcher was that)
    if v.iter()
        .zip(v.iter().skip(1))
        .all(|(a, b)| a.offset <= b.offset)
    {
        return;
    }
    let key = |v: &ChunkVec<Reloc>, i: usize| v.get(i).map_or(0, |r| r.offset);
    // the sift of the element at `root` down in the heap of the first `n`
    let sift = |v: &mut ChunkVec<Reloc>, mut root: usize, n: usize| loop {
        let Some(mut child) = root.checked_mul(2).and_then(|c| c.checked_add(1)) else {
            return;
        };
        if child >= n {
            return;
        }
        if child.saturating_add(1) < n && key(v, child) < key(v, child.saturating_add(1)) {
            child = child.saturating_add(1);
        }
        if key(v, root) >= key(v, child) {
            return;
        }
        v.swap(root, child);
        root = child;
    };
    let n = v.len();
    for root in (0..n / 2).rev() {
        sift(v, root, n);
    }
    for end in (1..n).rev() {
        v.swap(0, end);
        sift(v, 0, end);
    }
}

// ---- the ABI note (AC1b) ----

/// Why [`abi_note`] has no version pair to give. Every one is a refusal: a program with no usable note is not one this tree built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteError {
    /// Not an ELF64 little-endian file with a program header table inside it.
    BadElf,
    /// A `PT_NOTE` segment that is not entirely inside the file.
    BadSegment,
    /// A note whose header, name, descriptor or padding does not fit its segment.
    Malformed,
    /// A note with the ABI owner and type whose descriptor is not eight bytes.
    BadDesc,
    /// Two notes with the ABI owner and type.
    Duplicate,
    /// No `PT_NOTE`, or none holds a note with the ABI owner and type.
    Missing,
    /// The window the note is read through could not be had. (`abi_fits` answers `false`: a program whose note could not be read does not fit.)
    NoMemory,
}

impl From<NoMemory> for NoteError {
    fn from(_: NoMemory) -> NoteError {
        NoteError::NoMemory
    }
}

const PT_NOTE: u32 = 4;

fn le32(b: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(*b.first_chunk::<4>()?))
}
fn le64(b: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(*b.first_chunk::<8>()?))
}
/// The bytes needed after `n` to make a multiple of 4 (the padding of a note's name and descriptor).
fn pad4(n: u64) -> u64 {
    n.wrapping_neg() & 3
}

/// The ABI version pair `(major, minor)` a program was built against, from its `.note.sysabi` note (`abi::version`, SYSCALLS.md "ABI"): the one
/// note with the owner [`abi::version::NOTE_OWNER`], type [`abi::version::NOTE_TYPE`] and an eight-byte descriptor (two little-endian `u32`)
/// in any `PT_NOTE` segment. Separate from [`parse`], so that a caller that wants no note (the system library's load) does not ask for one.
/// Pure and panic-free on any input (INVARIANTS M7): the header, every `PT_NOTE` segment and every note in it are walked **in place** in the image, one note
/// header at a time (a segment of any size, none of it copied: KLIM4), with every offset and size added with checked arithmetic and compared with the segment's
/// end (a size, the padding after the name and after the descriptor, all inside the segment), and notes of other owners must be well formed too, since a
/// malformed segment is not one to trust.
pub fn abi_note(bytes: &[u8]) -> Result<(u32, u32), NoteError> {
    abi_note_source(bytes)
}

/// [`abi_note`] of an image a [`Source`] holds (a VMO read in pieces: `rt::spawn`).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (as `abi_note`'s callers: the loader's start at boot, user code's `rt::spawn`)
pub fn abi_note_source<S: Source + ?Sized>(src: &S) -> Result<(u32, u32), NoteError> {
    let mut r = Reader::new(src).map_err(|_| NoteError::NoMemory)?;
    let (_, _, phoff, phnum) = parse_header(&mut r).map_err(|_| NoteError::BadElf)?;
    let mut found: Option<(u32, u32)> = None;
    // (the notes' bytes all together are at most the file's: with a header table of 1,170 entries, each one naming the whole file, the work would be
    // 1,170 times the image: a segment that overlaps another's notes is malformed)
    let mut note_bytes = 0u64;
    for i in 0..phnum {
        let at = phoff.saturating_add((i as u64).saturating_mul(PHDR as u64));
        let mut ph = [0u8; PHDR];
        match r.at(at, PHDR) {
            Some(b) => ph.copy_from_slice(b),
            None => return Err(NoteError::BadElf),
        }
        if le32(&ph) == Some(PT_NOTE) {
            let (offset, filesz) = (ph.get(8..).and_then(le64), ph.get(32..).and_then(le64));
            let (Some(offset), Some(filesz)) = (offset, filesz) else {
                return Err(NoteError::BadElf);
            };
            let end = offset.checked_add(filesz).ok_or(NoteError::BadSegment)?;
            if end > src.len() {
                return Err(NoteError::BadSegment);
            }
            note_bytes = note_bytes.saturating_add(filesz);
            if note_bytes > src.len() {
                return Err(NoteError::Malformed);
            }
            scan_notes(&mut r, (offset, end), &mut found)?;
        }
    }
    found.ok_or(NoteError::Missing)
}

/// Whether the program `bytes` may run on a kernel whose ABI version is `running` (major, minor): it has a note (see [`abi_note`]) and
/// `abi::version::compatible` holds for the pair in it. A program with no usable note does not fit (AC1b: the strict answer). The one question
/// the kernel's loader and `rt::spawn` ask.
pub fn abi_fits(bytes: &[u8], running: (u32, u32)) -> bool {
    abi_fits_source(bytes, running)
}

/// [`abi_fits`] of an image a [`Source`] holds.
pub fn abi_fits_source<S: Source + ?Sized>(src: &S, running: (u32, u32)) -> bool {
    abi_note_source(src).is_ok_and(|built| abi::version::compatible(built, running))
}

/// Every note of the segment `[from, end)` of the image, `found` taking the ABI note (a second one, or one with a descriptor of the wrong size, is an error).
fn scan_notes<S: Source + ?Sized>(
    r: &mut Reader<'_, S>,
    (from, end): (u64, u64),
    found: &mut Option<(u32, u32)>,
) -> Result<(), NoteError> {
    let mut at = from;
    while at < end {
        at = one_note(r, at, end, found)?;
    }
    Ok(())
}

/// The note at `at` in the segment that ends at `end`: where the next begins. The 12-byte header, the name and the descriptor, each name and descriptor
/// followed by its padding to 4, must all be inside the segment (the padding too: a note whose padding runs past the segment is malformed).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the kernel reads a program's note in the loader's start at boot or in a kernel test; user code reads it in `rt::spawn`; the lint counts every `?` temporary, the real frame is small)
fn one_note<S: Source + ?Sized>(
    r: &mut Reader<'_, S>,
    at: u64,
    end: u64,
    found: &mut Option<(u32, u32)>,
) -> Result<u64, NoteError> {
    let bad = NoteError::Malformed;
    let head_end = at.checked_add(12).filter(|&e| e <= end).ok_or(bad)?;
    let mut head = [0u8; 12];
    head.copy_from_slice(r.at(at, 12).ok_or(bad)?);
    let (namesz, descsz, ty) = (
        u64::from(le32(&head).ok_or(bad)?),
        u64::from(head.get(4..).and_then(le32).ok_or(bad)?),
        head.get(8..).and_then(le32).ok_or(bad)?,
    );
    let desc_at = head_end
        .checked_add(namesz)
        .and_then(|e| e.checked_add(pad4(namesz)))
        .filter(|&e| e <= end)
        .ok_or(bad)?;
    let next = desc_at
        .checked_add(descsz)
        .and_then(|e| e.checked_add(pad4(descsz)))
        .filter(|&e| e <= end)
        .ok_or(bad)?;
    if namesz == abi::version::NOTE_OWNER.len() as u64 && ty == abi::version::NOTE_TYPE {
        let mut name = [0u8; 7];
        name.copy_from_slice(r.at(head_end, 7).ok_or(bad)?);
        if &name == abi::version::NOTE_OWNER {
            if descsz != abi::version::NOTE_DESC_BYTES as u64 {
                return Err(NoteError::BadDesc);
            }
            if found.is_some() {
                return Err(NoteError::Duplicate);
            }
            let mut desc = [0u8; 8];
            desc.copy_from_slice(r.at(desc_at, 8).ok_or(bad)?);
            let pair = (le32(&desc), desc.get(4..).and_then(le32));
            let (Some(major), Some(minor)) = pair else {
                return Err(bad);
            };
            *found = Some((major, minor));
        }
    }
    Ok(next)
}
