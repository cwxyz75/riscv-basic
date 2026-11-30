//! The system library in the kernel (AB7, KERNEL-V1-SPEC 3.1): `libsys.so`, built by `build.rs` and embedded, is made into two shared VMOs
//! once (its text, and its data page, which the kernel fills), and mapped into every process at a random place when the process is started.
//! The first thread gets the base in `a2`; the process records the base and the text range.

use super::*;
use libsys::page::{self, Page};

static IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libsys.so"));

/// One loadable segment of the library, as a VMO the kernel keeps.
struct Seg {
    vmo: u64,
    /// The first page, relative to the library's base.
    first: u64,
    pages: u64,
    perms: Perms,
}

pub(super) struct Lib {
    segs: Vec<Seg>,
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
pub(super) fn ensure(k: &mut kmem::Kmem) {
    if slot().is_none() {
        build_lib(k);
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
fn build_lib(k: &mut kmem::Kmem) {
    let parsed = elf::parse(IMAGE).expect("libsys.so is a valid ELF object");
    let mut segs = Vec::new();
    let mut text_end = 0;
    for seg in &parsed.segments {
        let (first, end) = seg.pages();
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
        segs.push(Seg {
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
    mm: &mut kcore::Mm<kmem::DirectMap>,
    vmos: &mut kcore::aspace::Vmos,
    jobs: &mut kcore::job::Jobs,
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
    // (the segments' region records, charged to the process's job before anything is mapped: T297)
    if let Err(e) = aspace.reserve_regions(jobs, lib.segs.len()) {
        return Err(match e {
            kcore::aspace::RegionError::Quota => Status::Quota,
            _ => Status::NoMemory,
        });
    }
    for (i, s) in lib.segs.iter().enumerate() {
        let mapped = map_segment(mm, vmos, jobs, job, aspace, (base + s.first * 4096, s));
        if let Err(e) = mapped {
            unmap_segments(
                mm,
                vmos,
                jobs,
                job,
                aspace,
                (base, lib.span, lib.segs.get(..i).unwrap_or_default()),
            );
            aspace.settle_regions(jobs);
            return Err(match e {
                kcore::aspace::RegionError::Quota => Status::Quota,
                _ => Status::NoMemory,
            });
        }
    }
    Ok((
        ksys::LibRange {
            base,
            text_start: base,
            text_end: base + lib.text_end,
        },
        lib.span,
    ))
}

/// Undo the segments of the library mapped so far: the regions start at known places; their tables go too (T297). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `map_into`: the segments lie inside the span placed for the library
#[inline(never)]
fn unmap_segments(
    mm: &mut kcore::Mm<kmem::DirectMap>,
    vmos: &mut kcore::aspace::Vmos,
    jobs: &mut kcore::job::Jobs,
    job: kcore::job::JobId,
    aspace: &mut AddressSpace,
    (base, span, done): (u64, u64, &[Seg]),
) {
    for d in done {
        let _ = aspace.unmap_region(mm, vmos, jobs, base + d.first * 4096);
    }
    aspace.release_tables(mm, jobs, job, base, span / 4096);
}

/// One segment of the library: its page tables built and charged to `job`, then the region mapped (T297); on a failure its tables are given back.
/// A frame of its own (KT13).
#[inline(never)]
fn map_segment(
    mm: &mut kcore::Mm<kmem::DirectMap>,
    vmos: &mut kcore::aspace::Vmos,
    jobs: &mut kcore::job::Jobs,
    job: kcore::job::JobId,
    aspace: &mut AddressSpace,
    (at, s): (u64, &Seg),
) -> Result<(), kcore::aspace::RegionError> {
    aspace.reserve_tables(mm, jobs, job, at, s.pages)?;
    aspace
        .map_region(vmos, at, s.pages, s.vmo, 0, s.perms)
        .inspect_err(|_| {
            aspace.release_tables(mm, jobs, job, at, s.pages);
        })
}

/// The mapper `process_start` calls (`ksys::StartMap`).
pub(super) struct KernelLib<'a> {
    pub mm: &'a mut kcore::Mm<kmem::DirectMap>,
    pub vmos: &'a mut kcore::aspace::Vmos,
}

impl ksys::StartMap for KernelLib<'_> {
    fn map(
        &mut self,
        aspace: &mut AddressSpace,
        jobs: &mut kcore::job::Jobs,
        job: kcore::job::JobId,
    ) -> Result<(ksys::LibRange, u64), Status> {
        map_into(self.mm, self.vmos, jobs, job, aspace)
    }
    fn unmap(
        &mut self,
        aspace: &mut AddressSpace,
        jobs: &mut kcore::job::Jobs,
        job: kcore::job::JobId,
        range: ksys::LibRange,
        span: u64,
    ) {
        let _ = aspace.unmap_range(self.mm, self.vmos, jobs, range.base, span);
        aspace.release_tables(self.mm, jobs, job, range.base, span / 4096);
    }
}
