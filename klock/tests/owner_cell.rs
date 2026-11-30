//! T255 (the PR 351 review): the owner-hart cell of the per-hart frame caches, on the host so Miri runs it. One thread owns the cell and works its
//! frame cache over a database behind a mutex; two others read the mirror throughout. The mirror is always a length the cache really had (at most
//! `CACHE_MAX`), the owner reads its own mirror exactly, and the database gets every frame back.
#![cfg(not(any(loom, shuttle)))]
use kcore::fcache::{FrameCache, Shared, CACHE_MAX};
use kcore::frame::{FrameDb, Pfn};
use klock::OwnerCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct Locked(Arc<Mutex<FrameDb>>);
impl Shared for Locked {
    fn refill(&mut self, out: &mut [Pfn]) -> usize {
        self.0.lock().unwrap().refill(out)
    }
    fn drain(&mut self, frames: &[Pfn]) {
        self.0.lock().unwrap().drain(frames)
    }
}

#[test]
fn the_owner_works_the_cache_while_others_read_the_mirror() {
    let rounds = if cfg!(miri) { 40 } else { 2000 };
    let cell = Arc::new(OwnerCell::new(FrameCache::new(), 0));
    let db = Arc::new(Mutex::new(FrameDb::new(0, 96)));
    let done = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let (cell, done) = (cell.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Acquire) {
                    let m = cell.mirror();
                    assert!(m <= CACHE_MAX, "a mirror of {m}");
                    std::thread::yield_now();
                }
            })
        })
        .collect();
    let mut shared = Locked(db.clone());
    let mut held = vec![];
    for i in 0..rounds {
        if i % 3 == 2 {
            if let Some(p) = held.pop() {
                // SAFETY: this thread is the cell's only owner, and nothing re-enters it (the host has no interrupts).
                unsafe { cell.with(|c| c.free_sole(p, &mut shared)) };
            }
        } else {
            // SAFETY: as above.
            if let Some(p) = unsafe { cell.with(|c| c.alloc(&mut shared)) } {
                held.push(p);
            }
        }
        // SAFETY: as above.
        let len = unsafe { cell.with(|c| c.len()) };
        assert_eq!(cell.mirror(), len, "the owner reads its own mirror exactly");
    }
    for p in held {
        // SAFETY: as above.
        unsafe { cell.with(|c| c.free_sole(p, &mut shared)) };
    }
    // SAFETY: as above.
    unsafe { cell.with(|c| c.flush(&mut shared)) };
    assert_eq!(cell.mirror(), 0);
    done.store(true, Ordering::Release);
    for r in readers {
        r.join().unwrap();
    }
    let db = db.lock().unwrap();
    assert_eq!(db.free_count(), 96);
    db.audit().unwrap();
}
