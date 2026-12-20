//! An allocator that can be told to refuse (NR10): while a thread has `forbid_allocation` running, every allocation it makes is counted (and the first one's size kept)
//! and the call fails afterwards, so a table operation that allocates is caught by name. A test binary declares it once:
//! `#[global_allocator] static A: noalloc::Guarded = noalloc::Guarded;`. Included by `#[path = "common/noalloc.rs"] mod noalloc;`.
#![allow(dead_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static FORBID: Cell<bool> = const { Cell::new(false) };
    static SEEN: Cell<usize> = const { Cell::new(0) };
    static FIRST: Cell<usize> = const { Cell::new(0) };
}

pub struct Guarded;

fn note(size: usize) {
    let _ = FORBID.try_with(|f| {
        if f.get() {
            let _ = SEEN.try_with(|s| {
                if s.get() == 0 {
                    let _ = FIRST.try_with(|x| x.set(size));
                }
                s.set(s.get() + 1);
            });
        }
    });
}

// SAFETY: forwards to the system allocator; the bookkeeping is per thread and allocates nothing.
unsafe impl GlobalAlloc for Guarded {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size());
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note(l.size());
        System.alloc_zeroed(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note(n);
        System.realloc(p, l, n)
    }
}

/// Run `f` and say how many allocations it made, and the first one's size.
pub fn count_allocations<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    SEEN.with(|s| s.set(0));
    FORBID.with(|b| b.set(true));
    let r = f();
    FORBID.with(|b| b.set(false));
    (r, SEEN.with(|s| s.get()), FIRST.with(|x| x.get()))
}

/// Run `f`, which must allocate nothing: a test that fails otherwise, naming `what`.
pub fn forbid_allocation<R>(what: &str, f: impl FnOnce() -> R) -> R {
    let (r, n, first) = count_allocations(f);
    assert_eq!(
        n, 0,
        "{what} allocated {n} times (the first of {first} bytes)"
    );
    r
}
