//! OD229 (review of #700): a VMO's promise is released as fast as its builds take the heap, and no faster. Every allocation the real index
//! makes inside a promised build (`kcore::pagemap::building_promised`) is recorded at what the kernel heap's frames hold for it (a slab
//! class's share of a frame, a run's whole frames, and a block grown into a new one taken again), and after every touch the total taken by the
//! VMO's builds is within what its promise has gone down by (`Vmos::promised_bytes`). So the heap's promised part, set to the promises at a
//! section's end, never falls below what the leaves still to build need because earlier builds took more than they gave back. Over VMOs of
//! one to a few hundred leaves, touched in order and out of order.
mod common;
use common::FakeMem;
use kcore::aspace::Vmos;
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::slab::{class_for, objects_per_slab, run_order};
use kcore::Mm;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Mutex;

const FRAME: u64 = 4096;

thread_local! {
    static TAKEN: Cell<u64> = const { Cell::new(0) };
}

/// What the kernel heap's frames hold for a block of `size` bytes at `align`.
fn cost(size: usize, align: usize) -> u64 {
    match class_for(size, align) {
        Some(c) => FRAME.div_ceil(objects_per_slab(c) as u64),
        None => (1u64 << run_order(size, align).unwrap_or(0)) * FRAME,
    }
}

fn note(size: usize, align: usize) {
    if kcore::pagemap::building_promised() {
        let _ = TAKEN.try_with(|t| t.set(t.get() + cost(size, align)));
    }
}

struct Recording;

// SAFETY: every call is passed to the system allocator unchanged; the record is the thread's own cell.
unsafe impl GlobalAlloc for Recording {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size(), l.align());
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        // (the kernel keeps a block that stays in its class or run order; any other is a new block)
        let same = match (class_for(l.size(), l.align()), class_for(new, l.align())) {
            (Some(a), Some(b)) => a == b,
            (None, None) => run_order(l.size(), l.align()) == run_order(new, l.align()),
            _ => false,
        };
        if !same {
            note(new, l.align());
        }
        System.realloc(p, l, new)
    }
}

#[global_allocator]
static A: Recording = Recording;

static ONE: Mutex<()> = Mutex::new(());

fn check(leaves: u64, order: &[u64]) {
    let mut mm = Mm {
        db: FrameDb::new(3000, 4000),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = vmos
        .create_in(&mut jobs, 64 * leaves, job, vmos.host_uids(1))
        .unwrap();
    let promised = vmos.promised_bytes();
    TAKEN.with(|t| t.set(0));
    for (n, &leaf) in order.iter().enumerate() {
        vmos.write(&mut mm, &mut jobs, id.id, leaf * 64 * FRAME, &[1])
            .unwrap();
        let taken = TAKEN.with(Cell::get);
        let released = promised - vmos.promised_bytes();
        assert!(
            taken <= released,
            "a VMO of {leaves} leaves, after {} touches (leaf {leaf}): its builds took {taken} bytes of frames, its promise went down {released}",
            n + 1
        );
    }
    assert_eq!(vmos.promised_bytes(), 0, "every leaf built");
    // (not vacuous: the builds were seen, and took about what the promise gave)
    let taken = TAKEN.with(Cell::get);
    assert!(taken > 0, "a VMO of {leaves} leaves: no build was seen");
}

#[test]
fn a_vmos_builds_never_take_more_than_its_promise_released() {
    let _one = ONE.lock().unwrap();
    for leaves in (1..=40).chain([63, 130, 300, 2100]) {
        let forward: Vec<u64> = (0..leaves).collect();
        check(leaves, &forward);
        let backward: Vec<u64> = (0..leaves).rev().collect();
        check(leaves, &backward);
        // (a stride that splits chunks in the middle)
        let mut strided: Vec<u64> = (0..leaves).step_by(3).collect();
        strided.extend((0..leaves).filter(|l| l % 3 != 0));
        check(leaves, &strided);
    }
}
