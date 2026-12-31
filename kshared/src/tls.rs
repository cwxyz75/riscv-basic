//! ELF thread-local storage, the arithmetic (DL5): RISC-V's TLS variant I, where `tp` points at the start of a thread's static TLS block and the thread
//! control block (TCB) lies below it. Pure: `rt::tls` does the memory, the threads and the locking.
//!
//! **A thread's allocation** ([`thread_layout`]) is `[TCB][static TLS][the blocks of the modules loaded since][DTV]`. A module's block starts at an
//! address congruent to its `p_vaddr` modulo its `p_align` ([`Module::skew`]), as the linker computed its offsets; the static modules are placed from `tp`
//! in load order, the executable first (`lld` puts its symbols at `p_vaddr % p_align` from `tp`).
//!
//! **The DTV** is `[generation, block of module 1, ..., block of module n]`. Modules are never unloaded (OD423), so the generation is the number of modules
//! and a DTV of generation `g` serves module ids `1..=g`.
//!
//! **What `dlopen` allocates** ([`chunk_layout`]) is one chunk for all the process's threads: a header, then one slot per thread, each
//! `[slot header][the new module's block][a DTV of the new generation]` (musl's design, OD441 (3)).

/// The most alignment a module or a block is given at least (the ABI's stack alignment, which C's `max_align_t` asks of `malloc` too).
pub const MIN_ALIGN: usize = 16;
/// The bytes of a slot's header in a chunk: the chunk's address and the thread's next slot.
pub const SLOT_HEADER: usize = 16;
/// `TLS_DTV_OFFSET` of the RISC-V psABI: a `DTPREL` value is the symbol's offset in its module's block less this.
pub const DTPREL_BIAS: usize = 0x800;

/// One module's TLS segment (`PT_TLS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Module {
    /// The bytes of the initial image (`.tdata`); the rest, to `memsz`, is zero (`.tbss`).
    pub filesz: usize,
    pub memsz: usize,
    /// A power of two.
    pub align: usize,
    /// `p_vaddr % align`.
    pub skew: usize,
}

impl Module {
    /// The module of a `PT_TLS` header's fields; `None` if they make no sense.
    pub fn new(vaddr: u64, filesz: u64, memsz: u64, align: u64) -> Option<Module> {
        let align = usize::try_from(align.max(1)).ok()?;
        if !align.is_power_of_two() || filesz > memsz {
            return None;
        }
        let skew = usize::try_from(vaddr).ok()? & align.wrapping_sub(1);
        Some(Module {
            filesz: usize::try_from(filesz).ok()?,
            memsz: usize::try_from(memsz).ok()?,
            align,
            skew,
        })
    }

    /// The lowest offset from `at` up that this module's block may start at (from a base aligned to `align`).
    pub fn place(&self, at: usize) -> Option<usize> {
        let mask = self.align.checked_sub(1)?;
        let gap = self.skew.wrapping_sub(at) & mask;
        at.checked_add(gap)
    }
}

/// `at` rounded up to `align` (a power of two).
pub fn round_up(at: usize, align: usize) -> Option<usize> {
    let mask = align.checked_sub(1)?;
    Some(at.checked_add(mask)? & !mask)
}

/// The bytes of a DTV of `count` modules.
pub fn dtv_bytes(count: usize) -> Option<usize> {
    count.checked_add(1)?.checked_mul(size_of::<usize>())
}

/// Place `modules` one after the other from `from`: `at(index, offset)` for each, and the end of the last.
pub fn walk(
    from: usize,
    modules: impl Iterator<Item = Module>,
    mut at: impl FnMut(usize, &Module, usize),
) -> Option<usize> {
    let mut end = from;
    for (i, m) in modules.enumerate() {
        let off = m.place(end)?;
        end = off.checked_add(m.memsz)?;
        at(i, &m, off);
    }
    Some(end)
}

/// A thread's allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadLayout {
    /// What the allocation is aligned to.
    pub align: usize,
    pub size: usize,
    /// Where `tp` points, from the start; the TCB is the `tcb_size` bytes below it.
    pub tp: usize,
    /// Where the DTV is, from the start.
    pub dtv: usize,
    /// The modules (the DTV's generation).
    pub count: usize,
}

/// The layout of a thread's allocation: a TCB of `tcb_size` bytes (a multiple of `tcb_align`), the `modules` (the static ones first, in load order)
/// placed from `tp`, and the DTV. `None` if it does not fit the address space.
pub fn thread_layout(
    tcb_size: usize,
    tcb_align: usize,
    modules: impl Iterator<Item = Module> + Clone,
) -> Option<ThreadLayout> {
    let align = modules
        .clone()
        .fold(tcb_align.max(MIN_ALIGN), |a, m| a.max(m.align));
    let tp = round_up(tcb_size, align)?;
    let mut count = 0usize;
    let end = walk(tp, modules, |i, _, _| count = i.saturating_add(1))?;
    let dtv = round_up(end, size_of::<usize>())?;
    let size = dtv.checked_add(dtv_bytes(count)?)?;
    Some(ThreadLayout {
        align,
        size,
        tp,
        dtv,
        count,
    })
}

/// A chunk of slots, one for each of some threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLayout {
    pub align: usize,
    pub size: usize,
    /// Where the first slot is, from the start of the chunk; the next is `stride` bytes on.
    pub first: usize,
    pub stride: usize,
    /// Where the DTV is, from the start of a slot. The modules' blocks are placed from [`SLOT_HEADER`] ([`walk`]).
    pub dtv: usize,
}

/// The layout of a chunk: `header` bytes, then a slot for each of `threads` threads holding the blocks of `modules` (those a thread does not have yet) and
/// a DTV of `count` modules. `None` if it does not fit the address space.
pub fn chunk_layout(
    header: usize,
    modules: impl Iterator<Item = Module> + Clone,
    count: usize,
    threads: usize,
) -> Option<ChunkLayout> {
    let align = modules.clone().fold(MIN_ALIGN, |a, m| a.max(m.align));
    let first = round_up(header, align)?;
    let end = walk(SLOT_HEADER, modules, |_, _, _| {})?;
    let dtv = round_up(end, size_of::<usize>())?;
    let stride = round_up(dtv.checked_add(dtv_bytes(count)?)?, align)?;
    let size = stride.checked_mul(threads)?.checked_add(first)?;
    Some(ChunkLayout {
        align,
        size,
        first,
        stride,
        dtv,
    })
}

const PT_LOAD: u32 = 1;
const PT_TLS: u32 = 7;
/// The size of an ELF64 program header.
pub const PHDR: usize = 56;

fn word(p: &[u8], at: usize) -> Option<u64> {
    let b = p.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes(b.try_into().ok()?))
}

fn kind(p: &[u8; PHDR]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

/// The `p_vaddr` of the `PT_LOAD` at file offset 0, which maps the ELF header.
fn header_vaddr(phdrs: &[[u8; PHDR]]) -> Option<u64> {
    let p = phdrs
        .iter()
        .find(|p| kind(p) == PT_LOAD && word(*p, 8) == Some(0))?;
    word(p, 16)
}

/// The module of a `PT_TLS` header, and its `p_vaddr`.
fn segment(p: &[u8; PHDR]) -> Option<(Module, u64)> {
    let vaddr = word(p, 16)?;
    let m = Module::new(vaddr, word(p, 32)?, word(p, 40)?, word(p, 48)?)?;
    Some((m, vaddr))
}

/// The TLS segment of a program whose program header table is `phdrs`, and where its initial image is **from the ELF header** (the `PT_LOAD` at file offset
/// 0 maps it). `Ok(None)`: no `PT_TLS`. `Err`: a `PT_TLS` that makes no sense.
#[allow(clippy::result_unit_err)]
pub fn program_tls(phdrs: &[u8]) -> Result<Option<(Module, u64)>, ()> {
    let phdrs = phdrs.as_chunks::<PHDR>().0;
    let Some(p) = phdrs.iter().find(|p| kind(p) == PT_TLS) else {
        return Ok(None);
    };
    let (m, vaddr) = segment(p).ok_or(())?;
    let first = header_vaddr(phdrs).ok_or(())?;
    Ok(Some((m, vaddr.checked_sub(first).ok_or(())?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn m(filesz: usize, memsz: usize, align: usize, skew: usize) -> Module {
        Module {
            filesz,
            memsz,
            align,
            skew,
        }
    }

    fn offsets(from: usize, mods: &[Module]) -> (Vec<usize>, usize) {
        let mut v = Vec::new();
        let end = walk(from, mods.iter().copied(), |_, _, o| v.push(o)).unwrap();
        (v, end)
    }

    #[test]
    fn a_module_keeps_its_vaddr_residue() {
        assert_eq!(Module::new(0x1048, 8, 24, 64), Some(m(8, 24, 64, 8)));
        assert_eq!(Module::new(0x1008, 0, 16, 0), Some(m(0, 16, 1, 0)));
        assert_eq!(Module::new(0, 8, 4, 8), None, "filesz over memsz");
        assert_eq!(Module::new(0, 0, 4, 24), None, "not a power of two");
    }

    #[test]
    fn static_modules_are_placed_from_tp() {
        // the executable's symbols are at `p_vaddr % p_align` from `tp`, over 16 too
        let mods = [m(4, 100, 64, 8), m(0, 16, 32, 0), m(1, 3, 1, 0)];
        assert_eq!(offsets(0, &mods), (std::vec![8, 128, 144], 147));
    }

    #[test]
    fn an_empty_tdata_with_a_tbss_takes_its_room() {
        let l = thread_layout(640, 16, [m(0, 40, 8, 0)].into_iter()).unwrap();
        assert_eq!(
            (l.align, l.tp, l.dtv, l.size, l.count),
            (16, 640, 680, 696, 1)
        );
    }

    #[test]
    fn a_thread_without_tls_has_a_tcb_and_an_empty_dtv() {
        let l = thread_layout(640, 16, core::iter::empty()).unwrap();
        assert_eq!(
            (l.align, l.tp, l.dtv, l.size, l.count),
            (16, 640, 640, 648, 0)
        );
    }

    #[test]
    fn a_thread_layout_with_alignment_over_16_and_a_later_module() {
        let l = thread_layout(640, 16, [m(4, 100, 64, 8)].into_iter()).unwrap();
        assert_eq!(
            (l.align, l.tp, l.dtv, l.size, l.count),
            (64, 640, 752, 768, 1)
        );
        let l = thread_layout(672, 16, [m(4, 100, 64, 8), m(8, 40, 128, 0)].into_iter()).unwrap();
        // tp = 768; module 1 at 776..876; module 2 at 896..936; the DTV of 3 words
        assert_eq!(
            (l.align, l.tp, l.dtv, l.size, l.count),
            (128, 768, 936, 960, 2)
        );
    }

    #[test]
    fn a_dlopen_chunk_holds_a_block_and_a_dtv_for_each_thread() {
        let one = [m(8, 40, 64, 0)];
        let c = chunk_layout(8, one.into_iter(), 3, 8).unwrap();
        // header to 64; a slot: its header, the block at 64..104, the DTV at 104..136, rounded to 192
        assert_eq!(
            (c.align, c.first, c.dtv, c.stride, c.size),
            (64, 64, 104, 192, 64 + 8 * 192)
        );
        let c = chunk_layout(8, [m(0, 5, 1, 0)].into_iter(), 1, 1).unwrap();
        assert_eq!(
            (c.align, c.first, c.dtv, c.stride, c.size),
            (16, 16, 24, 48, 64)
        );
        // the DTV grows with the generation
        assert_eq!(dtv_bytes(0), Some(8));
        assert_eq!(dtv_bytes(5), Some(48));
    }

    #[test]
    fn what_does_not_fit_is_refused() {
        let huge = m(0, usize::MAX - 8, 16, 0);
        assert_eq!(thread_layout(640, 16, [huge].into_iter()), None);
        assert_eq!(chunk_layout(8, [huge].into_iter(), 1, 1), None);
        assert_eq!(
            chunk_layout(8, [m(0, 1 << 40, 16, 0)].into_iter(), 1, 1 << 30),
            None
        );
    }

    fn phdr(kind: u32, offset: u64, vaddr: u64, filesz: u64, memsz: u64, align: u64) -> Vec<u8> {
        let mut p = kind.to_le_bytes().to_vec();
        p.extend_from_slice(&[0; 4]);
        for w in [offset, vaddr, vaddr, filesz, memsz, align] {
            p.extend_from_slice(&w.to_le_bytes());
        }
        p
    }

    #[test]
    fn the_programs_tls_segment_is_found_from_the_elf_header() {
        let load = phdr(PT_LOAD, 0, 0, 0x500, 0x500, 0x1000);
        assert_eq!(program_tls(&load), Ok(None));
        let mut t = load.clone();
        t.extend(phdr(PT_TLS, 0x1040, 0x2040, 4, 12, 64));
        assert_eq!(program_tls(&t), Ok(Some((m(4, 12, 64, 0), 0x2040))));
        let mut bad = load;
        bad.extend(phdr(PT_TLS, 0x1040, 0x2040, 16, 12, 64));
        assert_eq!(program_tls(&bad), Err(()));
    }
}
