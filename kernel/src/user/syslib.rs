//! The system library in the kernel (AB7, KERNEL-V1-SPEC 3.1): `libsys.so`, built by `build.rs` and embedded, is made into two shared VMOs
//! once (its text, and its data page, which the kernel fills), and mapped into every process at a random place when the process is started.
//! The first thread gets the base in `a2`; the process records the base and the text range.

use super::*;
use alloc::boxed::Box;
use core::sync::atomic::AtomicPtr;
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

/// The library, published once and never written again (OLF1: `process_start` reads it with no lock). Null until the first build.
static LIB: AtomicPtr<Lib> = AtomicPtr::new(core::ptr::null_mut());

fn lib() -> Option<&'static Lib> {
    // SAFETY: the pointer is null or a `Lib` leaked by `build_lib`, published with `Release` after it was made whole and never written or freed
    // after, so the `Acquire` load sees it whole.
    unsafe { LIB.load(Ordering::Acquire).as_ref() }
}

/// What the kernel puts in the data page.
fn page_contents() -> Page {
    let (mult, shift, base) = crate::timer::clock_params();
    Page {
        abi_version: page::ABI,
        abi_minor: page::ABI_MINOR,
        time_mult: mult,
        time_shift: shift,
        page_size: 4096,
        // (OD158 (4): from the device tree, every hart declaring the same, or the boot stopped: `dtb::require_extensions`)
        cbom_block: u64::from(crate::dtb::cache_blocks().0),
        cboz_block: u64::from(crate::dtb::cache_blocks().1),
        harts_online: crate::smp::online() as u64,
        flags: 0,
        time_base: base,
    }
}

/// The direct-map address of the data page's `harts_online` word (0 until the page exists): the harts store their count there as they go
/// offline and come back (T236, HT1), with no lock: one aligned store, which a program reads whole, the old count or the new.
static HARTS_ONLINE_WORD: AtomicU64 = AtomicU64::new(0);

/// Write the number of online harts into the data page (a hart that has just changed its own `online` flag, PM1; and the page's first
/// write). Takes no lock: the offline path runs with interrupts off on a hart leaving the scheduler (no `VMO` or `FRAME` there).
pub fn publish_harts_online() {
    // (a hart stores its `online` flag and then reads the address here; the page's first write stores the address and then reads the flags
    // here: the fence on both sides means at least one of the two sees the other's store, so no change is lost to the race; T261 review)
    core::sync::atomic::fence(Ordering::SeqCst);
    let at = HARTS_ONLINE_WORD.load(Ordering::SeqCst);
    if at == 0 {
        return; // (no process has started yet: the page is written with the count when it is made)
    }
    // SAFETY: `at` is the direct-map address of an aligned word inside the data page's frame, which the library's VMO holds for ever (it is
    // never released, decommitted or moved): the frame stays this page's. Programs map it read-only; the kernel's only writes are these
    // whole-word atomic stores (one hart at a time changes, `hart_set_online`; the page's first write is over before the address is published).
    let word = unsafe { &*(at as *const AtomicU64) };
    // (two writers, the page's first write and a hart's change, may cross: each checks after its store that the count has not moved, so
    // whichever stores last stores what the flags say; a flag changes before its hart stores)
    loop {
        let n = crate::smp::online() as u64;
        word.store(n, Ordering::SeqCst);
        if crate::smp::online() as u64 == n {
            break;
        }
    }
}

/// Make the library's VMOs, once (the first process start, which is the boot loader's start of `init`).
pub(super) fn ensure(mem: &mut dyn MemAccess<kmem::DirectMap>) {
    if lib().is_none() {
        build_lib(mem);
    }
}

/// Build the library now, if no program start has yet: the boot tests, before they take the baselines their leak checks compare against.
#[cfg(any(not(feature = "release"), feature = "release-suite"))]
pub fn build_system_library() {
    crate::irq::off(|| {
        let mut mem = crate::vmofam::Session::call();
        ensure(&mut mem);
        kcore::vmofam::MemAccess::end(&mut mem);
    });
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
        let uid = mem.uids(1).expect("a uid for the library's VMOs");
        let k = mem.fresh().expect("memory for the library's VMOs");
        k.vmos.reserve_one().expect("memory for the library's VMOs"); // (KT9: the slot's room first)
        let vref = k
            .vmos
            .create_in(k.jobs, end - first, kcore::job::JobId::ROOT, uid)
            .expect("memory for the library's VMOs");
        let id = vref.id;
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
            // (T236: where its `harts_online` word is, for the harts' own stores as they go offline and come back; the VMO is the kernel's
            // for ever and its page is committed, so the frame never changes)
            let pfn = k
                .vmos
                .frame(id, 0)
                .expect("the data page's frame, just written");
            // (T324: and pinned, so that the swap sweep never takes the page and leaves this address pointing into a free frame)
            k.mm.db
                .pin(pfn)
                .expect("the data page's frame can be pinned");
            let word = kmem::direct_base() + (pfn << 12) + (libsys::page::HARTS_ONLINE * 8) as u64;
            HARTS_ONLINE_WORD.store(word, Ordering::SeqCst);
            // (and the count again, after the address is published: a hart that changed between the page's write and the store above
            // found no address, so its change is in this one)
            publish_harts_online();
        }
        segs.push(ksys::LibSeg {
            vmo: vref,
            first,
            pages: end - first,
            perms: seg.perms,
        });
    }
    // (only the boot loader builds: no program can call `process_start` before its first start, so there is one writer)
    LIB.store(
        Box::into_raw(Box::new(Lib {
            segs,
            span: parsed.span,
            text_end,
        })),
        Ordering::Release,
    );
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
    let lib = lib().ok_or(Status::BadState)?;
    let base = ksys::place_anywhere(
        &mut |n| crate::entropy::placement_below(n),
        aspace,
        lib.span,
        None,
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
    fn span(&self) -> u64 {
        lib().map_or(0, |l| l.span)
    }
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
        if let Some(lib) = lib() {
            ksys::lib_unmap(mem, job, aspace, (range.base, span, &lib.segs));
        }
    }
}
