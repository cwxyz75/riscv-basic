//! IOL6: a domain's destruction frees the I/O address allocator's chunks (8 KiB bitmaps) **between** the memory sections, a slice at a time, and not inside
//! the section that credits the domain (`finish_destroy`'s `iova_step` loop): a counting allocator sees every 8 KiB free and whether the thread was inside a
//! `mem` or `frame` section of the host (a lock, in the kernel).
use abi::syscall as nr;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

mod common;
use common::iohost::*;
use common::*;

struct Counting;

thread_local! {
    static CHUNK_FREES: Cell<u64> = const { Cell::new(0) };
    static CHUNK_FREES_IN_SECTION: Cell<u64> = const { Cell::new(0) };
}

// SAFETY: every call is `System`'s; the counters are thread-local cells that never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if l.size() == 8192 && l.align() == 8 {
            let _ = CHUNK_FREES.try_with(|c| c.set(c.get() + 1));
            if IN_SECTION.try_with(Cell::get).unwrap_or(false) {
                let _ = CHUNK_FREES_IN_SECTION.try_with(|c| c.set(c.get() + 1));
            }
        }
        System.dealloc(p, l)
    }
}

#[global_allocator]
static A: Counting = Counting;

#[test]
fn a_destruction_frees_the_allocators_chunks_outside_its_sections() {
    if cfg!(miri) {
        return; // (a 30,721-page world: Miri's soak run has the iova tests, `iova_chunks`, at its own sizes)
    }
    const PAGES: u64 = 30_721; // from page 2048 of the window: one page into the second chunk
    let mem = IoMem::default();
    let mut h = Host::with_world(&mem, world_with_frames(64, 40_000));
    h.w.vmos.set_dma_total_cap(40_000);
    let res = h.resource();
    let d = h.domain(res, 7);
    let v = h.dma(res, PAGES);
    h.map(d, v, 0, PAGES, 1);
    let (before, before_in) = (CHUNK_FREES.get(), CHUNK_FREES_IN_SECTION.get());
    h.ok(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    h.settle();
    assert!(
        CHUNK_FREES.get() - before >= 2,
        "the two chunks were freed: {}",
        CHUNK_FREES.get() - before
    );
    assert_eq!(
        CHUNK_FREES_IN_SECTION.get() - before_in,
        0,
        "no chunk is freed inside a memory or frame section"
    );
}
