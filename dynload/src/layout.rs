//! Where a module's segments go: the ELF header and the program headers, checked, and the pieces a loader maps (DL1, OD446: RELRO is a piece of its own,
//! so that it can be mapped again read-only).

use crate::{half, headers, word, xword, Error, Headers};
use falloc::FVec;
use kshared::tls;

const PAGE: u64 = 4096;
const PT_LOAD: u32 = 1;
const PT_GNU_RELRO: u32 = 0x6474_e552;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const ET_DYN: u16 = 3;
const EM_RISCV: u16 = 243;
/// The bytes of an ELF64 header.
pub const EHDR: usize = 64;
/// The most program headers a module may have.
pub const MAX_PHDRS: u16 = 64;

/// What of the ELF header a loader needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ehdr {
    pub entry: u64,
    /// The program header table: its offset in the file and its entries.
    pub phoff: u64,
    pub phnum: u16,
}

impl Ehdr {
    /// The length of the program header table.
    pub fn phdr_bytes(&self) -> usize {
        usize::from(self.phnum).saturating_mul(tls::PHDR)
    }
}

/// Read and check an ELF header: a little-endian 64-bit RISC-V `ET_DYN`.
pub fn ehdr(bytes: &[u8]) -> Result<Ehdr, Error<'static>> {
    const BAD: Error<'static> = Error::Malformed("the ELF header");
    let h = bytes.get(..EHDR).ok_or(BAD)?;
    if h.get(..7) != Some(b"\x7fELF\x02\x01\x01".as_slice())
        || half(h, 16) != Some(ET_DYN)
        || half(h, 18) != Some(EM_RISCV)
        || usize::from(half(h, 54).ok_or(BAD)?) != tls::PHDR
    {
        return Err(BAD);
    }
    let phnum = half(h, 56).ok_or(BAD)?;
    if phnum == 0 || phnum > MAX_PHDRS {
        return Err(BAD);
    }
    Ok(Ehdr {
        entry: xword(h, 24).ok_or(BAD)?,
        phoff: xword(h, 32).ok_or(BAD)?,
        phnum,
    })
}

/// A `PT_LOAD` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Load {
    pub vaddr: u64,
    pub offset: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub write: bool,
    pub exec: bool,
    pub read: bool,
}

/// The `PT_LOAD` headers of a table of program headers, in the table's order.
pub fn loads(phdrs: &[u8]) -> impl Iterator<Item = Load> + '_ {
    phdrs.as_chunks::<{ tls::PHDR }>().0.iter().filter_map(|p| {
        if word(p, 0)? != PT_LOAD {
            return None;
        }
        let flags = word(p, 4)?;
        Some(Load {
            offset: xword(p, 8)?,
            vaddr: xword(p, 16)?,
            filesz: xword(p, 32)?,
            memsz: xword(p, 40)?,
            write: flags & PF_W != 0,
            exec: flags & PF_X != 0,
            read: flags & PF_R != 0,
        })
    })
}

/// Where a piece's bytes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The image's own pages from this offset (a whole page), mapped as they are.
    Image { offset: u64 },
    /// New memory: `len` bytes of the image from `offset`, `lead` bytes into the piece; the rest is zero.
    Fill { lead: u64, offset: u64, len: u64 },
}

/// A run of whole pages with one protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    /// The link address of its first page.
    pub vaddr: u64,
    pub pages: u64,
    pub write: bool,
    pub exec: bool,
    /// Written while the module is relocated, and read-only for good after it.
    pub relro: bool,
    pub source: Source,
}

impl Piece {
    pub fn bytes(&self) -> u64 {
        self.pages.saturating_mul(PAGE)
    }
    fn end(&self) -> u64 {
        self.vaddr.saturating_add(self.bytes())
    }
}

/// A module's layout.
#[derive(Debug)]
pub struct Layout {
    /// The first page's link address and the end of the last page.
    pub start: u64,
    pub end: u64,
    /// In address order, no two sharing a page.
    pub pieces: FVec<Piece>,
    pub headers: Headers,
}

impl Layout {
    /// The piece that holds all of the `len` bytes at link address `vaddr`.
    pub fn piece_at(&self, vaddr: u64, len: u64) -> Option<&Piece> {
        let end = vaddr.checked_add(len)?;
        self.pieces
            .iter()
            .find(|p| p.vaddr <= vaddr && end <= p.end())
    }

    /// Whether the `len` bytes at `vaddr` lie in memory a relocation may write (a writable piece's, RELRO included; two pieces side by side count
    /// as one).
    pub fn writable(&self, vaddr: u64, len: u64) -> bool {
        let Some(end) = vaddr.checked_add(len) else {
            return false;
        };
        let mut at = vaddr;
        for p in self.pieces.iter().filter(|p| p.write) {
            if p.vaddr <= at && at < p.end() {
                at = p.end();
            }
        }
        len > 0 && at >= end
    }
}

const BAD: Error<'static> = Error::Malformed("a loadable segment");

/// `at` down and up to a page.
fn down(at: u64) -> u64 {
    at & !(PAGE - 1)
}
fn up(at: u64) -> Result<u64, Error<'static>> {
    Ok(down(at.checked_add(PAGE - 1).ok_or(BAD)?))
}

/// The pages `[from, to)` of a segment that is copied: where the file's bytes of it lie in them.
fn fill(load: &Load, from: u64, to: u64) -> Result<Source, Error<'static>> {
    let first = load.vaddr.max(from);
    let last = load.vaddr.checked_add(load.filesz).ok_or(BAD)?.min(to);
    if last <= first {
        return Ok(Source::Fill {
            lead: 0,
            offset: 0,
            len: 0,
        });
    }
    Ok(Source::Fill {
        lead: first.checked_sub(from).ok_or(BAD)?,
        offset: load
            .offset
            .checked_add(first.checked_sub(load.vaddr).ok_or(BAD)?)
            .ok_or(BAD)?,
        len: last.checked_sub(first).ok_or(BAD)?,
    })
}

/// Lay out a module whose program header table is `phdrs` and whose image is `len` bytes. Refused: a segment that is writable and executable or not
/// readable, that does not fit the image, whose offset and address differ within a page, or that shares a page with the one before it; a `PT_GNU_RELRO`
/// that is not the start of one writable segment, or ends within a page of it.
pub fn layout(phdrs: &[u8], len: u64) -> Result<Layout, Error<'static>> {
    let headers = headers(phdrs)?;
    let mut relro: Option<(u64, u64)> = None;
    for p in phdrs.as_chunks::<{ tls::PHDR }>().0 {
        if word(p, 0) != Some(PT_GNU_RELRO) {
            continue;
        }
        let (at, size) = (xword(p, 16).ok_or(BAD)?, xword(p, 40).ok_or(BAD)?);
        if relro
            .replace((at, at.checked_add(size).ok_or(BAD)?))
            .is_some()
        {
            return Err(Error::Malformed("two PT_GNU_RELRO"));
        }
    }
    let mut pieces: FVec<Piece> = FVec::new();
    let mut relro_found = relro.is_none();
    let mut end = 0;
    for l in loads(phdrs) {
        if l.memsz == 0 {
            continue;
        }
        let file_end = l.offset.checked_add(l.filesz).ok_or(BAD)?;
        if !l.read
            || (l.write && l.exec)
            || l.filesz > l.memsz
            || file_end > len
            || l.offset % PAGE != l.vaddr % PAGE
        {
            return Err(BAD);
        }
        let first = down(l.vaddr);
        let last = up(l.vaddr.checked_add(l.memsz).ok_or(BAD)?)?;
        if !pieces.is_empty() && first < end {
            return Err(Error::Malformed("two segments share a page"));
        }
        end = last;
        let piece = |from: u64, to: u64, relro: bool, source: Source| Piece {
            vaddr: from,
            pages: (to.saturating_sub(from)) / PAGE,
            write: l.write,
            exec: l.exec,
            relro,
            source,
        };
        // (the pages of RELRO: from this segment's first, to where it says)
        let split = match relro {
            Some((at, stop)) if l.write && down(at) == first => {
                if at != l.vaddr || (stop < last && stop % PAGE != 0) {
                    return Err(Error::Malformed("PT_GNU_RELRO is not whole pages"));
                }
                relro_found = true;
                Some(up(stop)?.min(last))
            }
            _ => None,
        };
        if let Some(split) = split.filter(|&s| s > first) {
            pieces.try_push(piece(first, split, true, fill(&l, first, split)?))?;
            if split < last {
                pieces.try_push(piece(split, last, false, fill(&l, split, last)?))?;
            }
            continue;
        }
        // (what is not written, and is all in the file's whole pages, is mapped from the image as it is)
        let source = if !l.write && l.memsz == l.filesz && up(file_end)? <= up(len)? {
            Source::Image {
                offset: down(l.offset),
            }
        } else {
            fill(&l, first, last)?
        };
        pieces.try_push(piece(first, last, false, source))?;
    }
    if !relro_found {
        return Err(Error::Malformed("PT_GNU_RELRO is in no writable segment"));
    }
    let start = pieces.first().ok_or(BAD)?.vaddr;
    Ok(Layout {
        start,
        end,
        pieces,
        headers,
    })
}
