//! FA13: the room `netd` keeps for a connection's buffer want (`Parked::fit`, made when the connection is admitted, queued on its listener or not) is
//! part of what the connection is charged: `PARKED_BYTES_PER_CONN`, which `netd` adds to a connection's record, pays for the heap `fit` takes.

use proto::net::{Parked, PARKED_BYTES_PER_CONN};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
}

// SAFETY: every call is `System`'s, with a per-thread count beside it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.with(|c| c.set(c.get() + l.size() as isize));
        // SAFETY: the caller's contract.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.with(|c| c.set(c.get() - l.size() as isize));
        // SAFETY: the caller's contract.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;

#[test]
fn a_connections_charge_pays_for_its_parked_room() {
    // (the two chunks beyond the entries that each index keeps: a floor of the stack, not of a connection)
    const FLOOR: isize = 2048;
    for n in [1usize, 16, 64, 1000, 4096] {
        let before = LIVE.with(Cell::get);
        let mut p = Parked::default();
        // (one connection at a time, as they are admitted)
        for k in 1..=n {
            p.fit(k).unwrap();
        }
        let held = LIVE.with(Cell::get) - before;
        let charged = (n * PARKED_BYTES_PER_CONN) as isize;
        assert!(
            held <= charged + FLOOR,
            "{n} connections: {held} bytes held, {charged} charged"
        );
        drop(p);
        assert_eq!(LIVE.with(Cell::get), before);
    }
}
