//! The system library in the kernel (AB7, KERNEL-V1-SPEC 3.1): `libsys.so`, built by `build.rs` and embedded, is made into two shared VMOs
//! once (its text, and its data page, which the kernel fills), and mapped into every process at a random place when the process is started.
//! The first thread gets the base in `a2`; the process records the base and the text range.

use super::*;
use kcore::vmofam::MemAccess;
use libsys::page::{self, Page};

static IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libsys.so"));

pub(super) struct Lib {
    /// The loadable segments, each a VMO the kernel keeps (`first` is relative to the library's base). Made once, here, so that mapping and unmapping
    /// allocate nothing (KT9).
    segs: Vec<ksys::LibSeg>,
    /// The span of address space one mapping needs.
    span: u64,
    text_end: u64,
}

// (guarded by the big kernel lock, like the user state)
static mut LIB: Option<Lib> = None;

fn slot() -> &'static mut Option<Lib> {
    debug_assert!(
        crate::bkl::held(),
        "the library state needs the big kernel lock"
    );
    // SAFETY: the big kernel lock is held (debug-checked); every caller drops the reference before a context switch.
    unsafe { &mut *addr_of_mut!(LIB) }
}

/// What the kernel puts in the data page.
fn page_contents() -> Page {
    let (mult, shift, base) = crate::timer::clock_params();
    Page {
        abi_version: page::ABI,
        time_mult: mult,
        time_shift: shift,
        page_size: 4096,
        // RVA23 requires both extensions; the block sizes of the machines this runs on (QEMU `virt`) are 64 bytes
        cbom_block: 64,
        cboz_block: 64,
        harts_online: crate::smp::online() as u64,
        flags: 0,
        time_base: base,
    }
}

/// Make the library's VMOs, once (the first process start, which is the boot loader's start of `init`).
pub(super) fn ensure(mem: &mut dyn MemAccess<kmem::DirectMap>) {
    if slot().is_none() {
        build_lib(mem);
    }
}

/// `ensure`'s work, at the first process start: the boot loader's (`kmain` starts `init`, or the boot tests start their programs, before any
/// program can call `process_start`). Panics at boot-time on a library the loader cannot read: `build.rs` checked it.
#[allow(
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]
// INVARIANT: the object was built and checked by `build.rs` (a failure here means the kernel image is broken); `parse` checked every segment's offsets and sizes against the file and its
// addresses against the user limit
#[allow(clippy::large_stack_frames)]
// KT13: boot or test only, on a stack nothing else is under (the ELF parse, once, at the boot loader's first start)
#[cold]
#[inline(never)]
fn build_lib(mem: &mut dyn MemAccess<kmem::DirectMap>) {
    let parsed = elf::parse(IMAGE).expect("libsys.so is a valid ELF object");
    let mut segs = Vec::new();
    let mut text_end = 0;
    for seg in &parsed.segments {
        let (first, end) = seg.pages();
        // (each segment a family of its own, T305 B)
        let k = mem.fresh().expect("memory for the library's VMOs");
        k.vmos.reserve_one().expect("memory for the library's VMOs"); // (KT9: the slot's room first)
        let id = k.vmos.create(k.jobs, end - first);
        if seg.perms.exec {
            let bytes = &IMAGE[seg.offset as usize..(seg.offset + seg.filesz) as usize];
            k.vmos
                .write(k.mm, k.jobs, id, seg.vaddr % 4096, bytes)
                .expect("memory for the library's text");
            text_end = seg.vaddr + seg.filesz;
        } else {
            // the data page: written now, so that its frame exists before any process maps it
            k.vmos
                .write(k.mm, k.jobs, id, 0, &page_contents().to_bytes())
                .expect("memory for the library's data page");
        }
        segs.push(ksys::LibSeg {
            vmo: id,
            first,
            pages: end - first,
            perms: seg.perms,
        });
    }
    *slot() = Some(Lib {
        segs,
        span: parsed.span,
        text_end,
    });
}

/// Map the library into `aspace` at a random place: the text read-only and executable, the data page read-only. `Err(NoMemory)` when no gap is left or
/// the address space has too many regions (nothing is left mapped then).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: `base` was placed with room for `lib.span`, which covers every segment (`parse` computed it from them), so the sums stay inside the arena and the user half
pub(super) fn map_into(
    mem: &mut dyn MemAccess<kmem::DirectMap>,
    job: kcore::job::JobId,
    aspace: &mut AddressSpace,
) -> Result<(ksys::LibRange, u64), Status> {
    let lib = slot().as_ref().ok_or(Status::BadState)?;
    let base = ksys::place_anywhere(
        &mut |n| crate::entropy::placement_below(n),
        aspace,
        lib.span,
    )
    .ok_or(Status::NoMemory)?;
    // (the segments' records and page tables are charged to the process's job as they are mapped, exactly: T297)
    ksys::lib_map(mem, job, aspace, (base, lib.span, &lib.segs))?;
    Ok((
        ksys::LibRange {
            base,
            text_start: base,
            text_end: base + lib.text_end,
        },
        lib.span,
    ))
}

/// The mapper `process_start` calls (`ksys::StartMap`).
pub(super) struct KernelLib;

impl ksys::StartMap<kmem::DirectMap> for KernelLib {
    fn map(
        &mut self,
        aspace: &mut AddressSpace,
        mem: &mut dyn MemAccess<kmem::DirectMap>,
        job: kcore::job::JobId,
    ) -> Result<(ksys::LibRange, u64), Status> {
        map_into(mem, job, aspace)
    }
    fn unmap(
        &mut self,
        aspace: &mut AddressSpace,
        mem: &mut dyn MemAccess<kmem::DirectMap>,
        job: kcore::job::JobId,
        range: ksys::LibRange,
        span: u64,
    ) {
        // (the segments are known: the library's list is rebuilt from the kernel's own)
        if let Some(lib) = slot().as_ref() {
            ksys::lib_unmap(mem, job, aspace, (range.base, span, &lib.segs));
        }
    }
}
