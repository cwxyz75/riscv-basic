//! T297 fixer: the table of VMOs asks the heap for small blocks only, however many VMOs there are. A VMO's slot is a third of a KiB; in one `Vec` the table
//! doubled to 1.3 MiB at 2048 VMOs (the old block alive while the new one was made), and a release kernel whose heap was fragmented had no such hole while
//! it had many times that much free: `thread_spawn` failed with NO_MEMORY at the 2049th VMO (the release ktests of the epic smoke at 019b99ef). A debug
//! kernel lays its heap out differently and never saw it, so the property is checked here where the size of the requests is visible: the largest block the
//! table ever asks for stays a few tens of KiB (a chunk of slots), not a multiple of the number of VMOs.
//!
//! T305 A: the free list of slots is threaded through the free slots (it was a `Vec<u32>` of indices, 4 bytes a VMO, that doubled the same way):
//! making and freeing 20,000 VMOs in a random order never asks for more than one chunk of slots (`VMO_SLOT_CHUNK_BYTES`).
mod common;
use common::FakeMem;
use kcore::aspace::{Vmos, VMO_SLOT_CHUNK_BYTES};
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

/// The tests of this file run one at a time: `LARGEST` is the whole process's, and one test's reset must not see another's blocks.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The most one request of the table may be: a chunk of slots with room to spare, far below what a table of 6000 slots in one block takes (about 2 MiB).
const BOUND: usize = 64 * 1024;

#[test]
fn a_table_of_thousands_of_vmos_never_asks_for_a_large_block() {
    const VMOS: usize = 6000;
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
        ids.push(vmos.create(&mut jobs, 1).id);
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
        let _ = vmos.create(&mut jobs, 1).id;
    }
    let again = LARGEST.load(Ordering::Relaxed);
    assert!(
        again <= BOUND,
        "a block of {again} bytes in the second round"
    );
}

/// A small deterministic generator (xorshift64*), so that a failure names its order.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// T305 A: 20,000 VMOs made and freed in a random order (a walk up to 20,000 live, then every one freed in a shuffled order, twice over): the largest
/// block the table and its free list ask for is at most one chunk of slots. The free list as a `Vec<u32>` (the mutation) asks for 128 KiB on the
/// way down.
#[test]
fn twenty_thousand_vmos_in_a_random_order_ask_for_at_most_a_chunk() {
    const VMOS: usize = 20_000;
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut mm = Mm {
        db: FrameDb::new(64, 4),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let mut vmos = Vmos::new();
    let mut rng = Rng(0x7305_a5ee_d001);
    let mut live: Vec<u64> = Vec::with_capacity(VMOS);
    LARGEST.store(0, Ordering::Relaxed);
    for _round in 0..2 {
        // up: two makes to each free, at random, until 20,000 are live
        while live.len() < VMOS {
            if !live.is_empty() && rng.below(3) == 0 {
                let id = live.swap_remove(rng.below(live.len()));
                vmos.release(&mut mm, &mut jobs, id).unwrap();
            } else {
                vmos.reserve_one().unwrap();
                live.push(vmos.create(&mut jobs, 1).id);
            }
        }
        // down: every one, in a random order
        while !live.is_empty() {
            let id = live.swap_remove(rng.below(live.len()));
            vmos.release(&mut mm, &mut jobs, id).unwrap();
        }
        assert_eq!(vmos.count(), 0);
    }
    let largest = LARGEST.load(Ordering::Relaxed);
    assert!(
        largest <= VMO_SLOT_CHUNK_BYTES,
        "a block of {largest} bytes was asked for while {VMOS} VMOs were made and freed (at most a chunk, {VMO_SLOT_CHUNK_BYTES})"
    );
}
