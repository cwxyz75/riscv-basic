//! T297 fixer: the table of VMOs asks the heap for small blocks only, however many VMOs there are. A VMO's slot is a third of a KiB; in one `Vec` the table
//! doubled to 1.3 MiB at 2048 VMOs (the old block alive while the new one was made), and a release kernel whose heap was fragmented had no such hole while
//! it had many times that much free: `thread_spawn` failed with NO_MEMORY at the 2049th VMO (the release ktests of the epic smoke at 019b99ef). A debug
//! kernel lays its heap out differently and never saw it, so the property is checked here where the size of the requests is visible: the largest block the
//! table ever asks for stays a few tens of KiB (a chunk of slots), not a multiple of the number of VMOs.
mod common;
use common::FakeMem;
use kcore::aspace::Vmos;
use kcore::frame::FrameDb;
use kcore::job::Jobs;
use kcore::Mm;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The largest single block asked for since the last reset.
static LARGEST: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: every call is passed to the system allocator unchanged; the counter is an atomic.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LARGEST.fetch_max(l.size(), Ordering::Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        LARGEST.fetch_max(new, Ordering::Relaxed);
        System.realloc(p, l, new)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// The most one request of the table may be: a chunk of slots with room to spare, far below what a table of 6000 slots in one block takes (about 2 MiB).
const BOUND: usize = 64 * 1024;

#[test]
fn a_table_of_thousands_of_vmos_never_asks_for_a_large_block() {
    const VMOS: usize = 6000;
    let mut mm = Mm {
        db: FrameDb::new(64, 4),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut vmos = Vmos::new();
    // (the test's own bookkeeping is reserved first, so that its `Vec` does not count)
    let mut ids: Vec<u64> = Vec::with_capacity(VMOS);
    LARGEST.store(0, Ordering::Relaxed);
    for _ in 0..VMOS {
        vmos.reserve_one().unwrap();
        ids.push(vmos.create(&mut jobs, 1));
    }
    assert_eq!(ids.len(), VMOS);
    let largest = LARGEST.load(Ordering::Relaxed);
    assert!(
        largest <= BOUND,
        "a block of {largest} bytes was asked for while {VMOS} VMOs were made (at most {BOUND})"
    );
    // every VMO is where its id says, and they go again (the slots are reused: a later one needs no new block)
    for &id in &ids {
        assert!(vmos.exists(id), "VMO {id:#x} is in its slot");
    }
    for &id in &ids {
        let _ = vmos.release(&mut mm, &mut jobs, id);
    }
    LARGEST.store(0, Ordering::Relaxed);
    for _ in 0..VMOS {
        vmos.reserve_one().unwrap();
        let _ = vmos.create(&mut jobs, 1);
    }
    let again = LARGEST.load(Ordering::Relaxed);
    assert!(
        again <= BOUND,
        "a block of {again} bytes in the second round"
    );
}
