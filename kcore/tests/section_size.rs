//! HR1 (A3, OD499): a section a call holds is fitted for the call alone, so its size does not depend on how many threads wait or how many
//! ports live: no job pays for a held section, so nothing in it may grow with the machine.

use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::observe::{ObsKind, Section, Via};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

const MASK: u32 = 1 << 24;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    /// The same as the allocator charges it (`charged_bytes`: a slab class or a run of frames).
    static CHARGED: Cell<isize> = const { Cell::new(0) };
}

fn count(bytes: usize, sign: isize) {
    LIVE.with(|c| c.set(c.get() + sign * bytes as isize));
    CHARGED.with(|c| c.set(c.get() + sign * kcore::job::charged_bytes(bytes as u64) as isize));
}

struct Bytes;
// SAFETY: forwards to the system allocator; the count is per thread and allocates nothing.
unsafe impl GlobalAlloc for Bytes {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count(l.size(), 1);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count(l.size(), -1);
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        count(l.size(), -1);
        count(n, 1);
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Bytes = Bytes;

/// The heap bytes a call's section holds after it is fitted and has signalled an event that every thread waits on, on a registry with `threads` waiting
/// threads and `ports` live ports.
fn held_by_a_section(threads: u64, ports: usize) -> isize {
    let mut registry = kcore::object::Registry::<KObj>::new();
    registry.set_obs_capacity(16_384).unwrap();
    let mut own = kcore::ipc::KOwned::with(registry);
    let mut t = HandleTable::new(4096);
    let event = {
        let mut reg = own.cx();
        for _ in 0..ports {
            port_create(&mut reg, &mut t).unwrap();
        }
        let event = event_create(&mut reg, &mut t).unwrap();
        let obj = t.get(event).unwrap().obj;
        let via = Via {
            table: t.id(),
            handle: event.0,
        };
        for th in 1..=threads {
            reg.obs_admit(th).unwrap();
            assert!(reg.obs_register(th, obj, ObsKind::Mask(MASK), via).unwrap());
        }
        event
    };
    let before = LIVE.with(Cell::get);
    let mut section = Section::new();
    fit(&mut section, &own.reg);
    object_signal(&mut Kobjs::new(&own.reg, &mut section), &t, event, 0, MASK).unwrap();
    let held = LIVE.with(Cell::get) - before;
    drop(section);
    held
}

/// (the one line that differs with the code before HR1, where the room was fitted to the registry: `section.fit(reg.shared())`)
fn fit(section: &mut Section, _reg: &kcore::object::Registry<KObj>) {
    section.fit_call().unwrap();
}

#[test]
fn a_held_section_does_not_grow_with_the_threads_or_the_ports() {
    let small = held_by_a_section(10, 8);
    let large = held_by_a_section(10_000, 1_000);
    println!("a fitted section holds {small} bytes with 10 waiting threads and 8 ports, {large} with 10000 and 1000");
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

/// HR2: what a thread is charged, when it is made, for the section it can hold (`kcore::job::THREAD_SECTION_BYTES`) is what a section fitted for a call
/// holds of the heap, the box it lives in included, as the allocator charges it. A thread holds one of these or a hot call's buffers, never both (a debug
/// kernel asks it at every point a thread can leave its hart), and the buffers are the smaller.
#[test]
fn a_thread_is_charged_for_what_a_fitted_section_holds() {
    let before = CHARGED.with(Cell::get);
    let mut section = kcore::fbox::FBox::try_new_with(Section::new).ok().unwrap();
    section.fit_call().unwrap();
    let held = (CHARGED.with(Cell::get) - before) as u64;
    drop(section);
    let before = CHARGED.with(Cell::get);
    let mut answer = kcore::observe::Answer::new();
    answer.fit().unwrap();
    let bufs = (CHARGED.with(Cell::get) - before) as u64;
    println!("a fitted section is charged {held} bytes, a hot answer's buffers {bufs}");
    assert_eq!(held, kcore::job::THREAD_SECTION_BYTES);
    assert!(bufs <= held);
}
