//! HR1 (A3, OD499): a section a call holds is fitted for the call alone, so its size does not depend on how many threads wait or how many
//! ports live: no job pays for a held section, so nothing in it may grow with the machine.

use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::observe::Section;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
}

struct Bytes;
// SAFETY: forwards to the system allocator; the count is per thread and allocates nothing.
unsafe impl GlobalAlloc for Bytes {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.with(|c| c.set(c.get() + l.size() as isize));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.with(|c| c.set(c.get() - l.size() as isize));
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        LIVE.with(|c| c.set(c.get() + n as isize - l.size() as isize));
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Bytes = Bytes;

/// The heap bytes a section holds after it is fitted for a call, on a registry with `threads` admitted threads and `ports` live ports.
fn held_by_a_section(threads: u64, ports: usize) -> isize {
    let mut registry = kcore::object::Registry::<KObj>::new();
    registry.set_obs_capacity(16_384).unwrap();
    let mut own = kcore::ipc::KOwned::with(registry);
    let mut reg = own.cx();
    let mut t = HandleTable::new(4096);
    for _ in 0..ports {
        port_create(&mut reg, &mut t).unwrap();
    }
    for th in 1..=threads {
        reg.obs_admit(th).unwrap();
    }
    let before = LIVE.with(Cell::get);
    let mut section = Section::new();
    section.fit_call().unwrap();
    let held = LIVE.with(Cell::get) - before;
    drop(section);
    held
}

#[test]
fn a_held_section_does_not_grow_with_the_threads_or_the_ports() {
    let small = held_by_a_section(10, 8);
    let large = held_by_a_section(10_000, 1_000);
    println!("a fitted section holds {small} bytes with 10 threads and 8 ports, {large} with 10000 and 1000");
    assert_eq!(small, large);
}

/// The bytes a call on the hot path holds away from its hart while it sleeps or is preempted: the buffers for the notes a removed handle
/// leaves (`Answer::take_bufs`), the same at any scale.
fn handed_over() -> isize {
    let before = LIVE.with(Cell::get);
    let mut answer = kcore::observe::Answer::new();
    answer.fit().unwrap();
    let bufs = answer.take_bufs().expect("fitted and empty");
    let held = LIVE.with(Cell::get) - before;
    drop(bufs);
    held
}

#[test]
fn what_a_hot_call_holds_is_a_fixed_size() {
    let bytes = handed_over();
    println!("the buffers a hot-path call holds are {bytes} bytes");
    // (no argument to vary: `fit` takes none and reads no registry; the bound keeps it from growing unnoticed)
    assert!(bytes > 0 && bytes <= 16 * 1024);
}
