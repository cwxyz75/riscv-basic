//! STR6 (OD394): a writer refused at its job's limit and the pages written back, under loom and shuttle (`kcore::dirty`). The job lock is a mutex over the level's queue ([`VecDQueue`]);
//! the room the charge looks at is an atomic; the **look** after the link is the charge made again, as the kernel's section is. A cleaner stands for the pager: it gives the room back
//! (the ledger's credit), lowers the count, asks `credited` and wakes under the lock.
//!
//! **Whatever the interleaving: a writer that waited always ends (a wake is never lost); a writer ends with QUOTA only when no page is left to wait for; the wakes made never exceed the
//! pages that came back; and each page's room goes to one writer.** Scenarios: (4) three pages dirty and two cleaned, the wakes held to the pages; (1) two writers, one page cleaned (one gets it, the other has none to wait for); (2) two writers, two pages
//! cleaned (both get one); (3) one writer, and the page cleaned while it links.
//!
//! Scenarios (5) and (6): the wake is **deferred** to another thread (the memory worker's `DIRTY_WORK`: the credit is made where the page came back, the wake later), for one page with two writers and
//! for two pages of three. The stack of levels owed a wake itself (`Jobs::dirty_wake_push` and `dirty_wake_pop`) is not modelled: it is covered by the census boot and the review.
//!
//! Negative controls (each must FAIL): `fault-dirty-defer-drop` (a **harness self-check**, not a mutation of kernel code: the deferred wake is never run, which the scenarios must notice), `fault-dirty-link-after-look` (the writer looks at the count before it raises the word the credits read: a lost wake) and
//! `fault-dirty-wake-all` (a wake that wakes every writer: more wakes than pages).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test dirty_wait --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test dirty_wait --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::dirty::{Level, VecDQueue};
use std::sync::Arc;

#[cfg(loom)]
use loom::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Condvar, Mutex,
    },
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Condvar, Mutex,
    },
    thread,
};

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        let f = Arc::new(f);
        let g = f.clone();
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

struct World {
    level: Level,
    /// The job's lock over its list.
    q: Mutex<VecDQueue>,
    cv: Condvar,
    /// The room the charge looks at (the ledger's).
    room: AtomicUsize,
    quota: AtomicUsize,
    done: AtomicUsize,
    /// The wakes made, and the pages credited.
    woken: AtomicUsize,
    credited: AtomicUsize,
}

impl World {
    fn new(dirty: u64, room: usize) -> Arc<World> {
        let w = World {
            level: Level::new(),
            q: Mutex::new(VecDQueue::default()),
            cv: Condvar::new(),
            room: AtomicUsize::new(room),
            quota: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            woken: AtomicUsize::new(0),
            credited: AtomicUsize::new(0),
        };
        w.level.paid.store(dirty, Ordering::SeqCst);
        Arc::new(w)
    }

    /// The charge: one page of room, or a refusal.
    fn charge(&self) -> bool {
        let mut r = self.room.load(Ordering::SeqCst);
        loop {
            if r == 0 {
                return false;
            }
            match self
                .room
                .compare_exchange(r, r - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(now) => r = now,
            }
        }
    }

    /// A writer of one page: the kernel's loop (`user::stream`).
    fn writer(&self, id: usize) {
        {
            self.q.lock().unwrap().name(id, id as u64 + 1);
        }
        loop {
            if self.charge() {
                self.done.fetch_add(1, Ordering::SeqCst);
                return;
            }
            // (refused at the level: arrive, then look again)
            let linked = {
                let mut q = self.q.lock().unwrap();
                self.level.arrive(&mut *q, id)
            };
            if !linked {
                // (nothing is counted: one more charge, for pages that came back meanwhile, then QUOTA)
                if !self.charge() {
                    self.quota.fetch_add(1, Ordering::SeqCst);
                } else {
                    self.done.fetch_add(1, Ordering::SeqCst);
                }
                return;
            }
            if self.charge() {
                let stale = {
                    let mut q = self.q.lock().unwrap();
                    !self.level.leave(&mut *q, id)
                };
                self.done.fetch_add(1, Ordering::SeqCst);
                if stale {
                    // (a wake took the node while the writer's own look found the room: the wake is passed on, as a credit of the page it was for)
                    self.credited.fetch_add(1, Ordering::SeqCst);
                    // (the kernel's `dirty_pass_on`: a credit of the one page it was for, not an ending)
                    self.wake_some(false);
                }
                return;
            }
            // (sleep until a wake took the node off the list)
            let mut q = self.q.lock().unwrap();
            while !q.is_woken(id) {
                q = self.cv.wait(q).unwrap();
            }
            q.rearm(id);
            drop(q);
        }
    }

    /// One page written back: the room, the count, the credit, the wake.
    fn clean(&self) {
        self.room.fetch_add(1, Ordering::SeqCst);
        let emptied = self.level.paid.fetch_sub(1, Ordering::SeqCst) == 1;
        self.credited.fetch_add(1, Ordering::SeqCst);
        self.wake_some(emptied);
    }

    /// A credit of one page: the look at the word, and the wake.
    fn wake_some(&self, emptied: bool) {
        if self.level.credited(1, emptied) {
            self.wake_loop();
        }
    }

    /// The wake under the level's lock, a few at a time, until nothing more is owed with a writer linked.
    fn wake_loop(&self) {
        loop {
            let mut out = [0u64; 4];
            let (n, more) = {
                let mut q = self.q.lock().unwrap();
                self.level.wake(&mut *q, &mut out)
            };
            self.woken.fetch_add(n, Ordering::SeqCst);
            if n > 0 {
                self.cv.notify_all();
            }
            if !more {
                break;
            }
        }
    }

    /// One page written back, the wake **deferred** (the kernel's `Session::end` leaves it to the memory worker): the credit is made where the page came back, and the wake is another thread's
    /// (`spawn`: returned, to be joined at the end of the test, so that it runs whenever it likes against the writers' links, looks and sleeps and the next credit), or, with `spawn` false,
    /// the caller's own (a later credit's wake that finds the first still to run).
    fn clean_deferred(self: &Arc<World>, spawn: bool) -> Option<thread::JoinHandle<()>> {
        self.room.fetch_add(1, Ordering::SeqCst);
        let emptied = self.level.paid.fetch_sub(1, Ordering::SeqCst) == 1;
        self.credited.fetch_add(1, Ordering::SeqCst);
        if !self.level.credited(1, emptied) || cfg!(feature = "fault-dirty-defer-drop") {
            return None;
        }
        if spawn {
            let w = self.clone();
            Some(thread::spawn(move || w.wake_loop()))
        } else {
            self.wake_loop();
            None
        }
    }

    /// The credit of a VMO that **ends** while the count stays above 0 and no room came at this level (`dirty_sub_ending`): the count falls by one, everyone linked is owed one wake, and the wake is
    /// another thread's (`spawn`).
    fn end_deferred(self: &Arc<World>, spawn: bool) -> Option<thread::JoinHandle<()>> {
        self.level.paid.fetch_sub(1, Ordering::SeqCst);
        if !self.level.credited(1, true) {
            return None;
        }
        if spawn {
            let w = self.clone();
            Some(thread::spawn(move || w.wake_loop()))
        } else {
            self.wake_loop();
            None
        }
    }

    fn check(&self, done: usize, quota: usize, bounded: bool) {
        assert_eq!(
            self.done.load(Ordering::SeqCst),
            done,
            "writers that were served"
        );
        assert_eq!(
            self.quota.load(Ordering::SeqCst),
            quota,
            "writers that got QUOTA"
        );
        // (a count that reached 0 owes every writer a wake: only a count that did not is held to the pages)
        assert!(
            !bounded || self.woken.load(Ordering::SeqCst) <= self.credited.load(Ordering::SeqCst),
            "more wakes than pages that came back"
        );
        let q = self.q.lock().unwrap();
        assert!(q.nodes.is_empty(), "a node is left linked");
        assert_eq!(
            self.level.waiting.load(Ordering::SeqCst),
            0,
            "a waiter is still counted"
        );
    }
}

#[test]
fn two_writers_one_page_cleaned() {
    explore(|| {
        let w = World::new(1, 0);
        let a = {
            let w = w.clone();
            thread::spawn(move || w.writer(1))
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || w.writer(2))
        };
        let c = {
            let w = w.clone();
            thread::spawn(move || w.clean())
        };
        a.join().unwrap();
        b.join().unwrap();
        c.join().unwrap();
        w.check(1, 1, false);
    });
}

#[test]
fn two_writers_two_pages_cleaned() {
    explore(|| {
        let w = World::new(2, 0);
        let a = {
            let w = w.clone();
            thread::spawn(move || w.writer(1))
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || w.writer(2))
        };
        let c = {
            let w = w.clone();
            thread::spawn(move || {
                w.clean();
                w.clean();
            })
        };
        a.join().unwrap();
        b.join().unwrap();
        c.join().unwrap();
        w.check(2, 0, false);
    });
}

#[test]
fn the_wakes_made_never_exceed_the_pages_that_came_back() {
    explore(|| {
        // (three pages dirty, two cleaned: the count stays above 0, so the wakes are held to the pages)
        let w = World::new(3, 0);
        let a = {
            let w = w.clone();
            thread::spawn(move || w.writer(1))
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || w.writer(2))
        };
        let c = {
            let w = w.clone();
            thread::spawn(move || {
                w.clean();
                w.clean();
            })
        };
        a.join().unwrap();
        b.join().unwrap();
        c.join().unwrap();
        w.check(2, 0, true);
    });
}

#[test]
fn a_page_cleaned_while_the_writer_links() {
    explore(|| {
        let w = World::new(1, 0);
        let a = {
            let w = w.clone();
            thread::spawn(move || w.writer(1))
        };
        let c = {
            let w = w.clone();
            thread::spawn(move || w.clean())
        };
        a.join().unwrap();
        c.join().unwrap();
        w.check(1, 0, false);
    });
}

/// The wake is the memory worker's, not the cleaner's (`deferred::DIRTY_WORK`): whatever the interleaving of the worker's wake with the writers' links, looks and sleeps, no wake is lost, a
/// writer that waited always ends, and the wakes never exceed the pages.
#[test]
fn a_wake_left_to_another_thread_is_never_lost() {
    explore(|| {
        let w = World::new(1, 0);
        let a = {
            let w = w.clone();
            thread::spawn(move || w.writer(1))
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || w.writer(2))
        };
        // (the test's own thread is the cleaner: loom allows four threads, and the wake's is the fourth)
        let d = w.clean_deferred(true);
        a.join().unwrap();
        b.join().unwrap();
        d.map(|d| d.join().unwrap());
        w.check(1, 1, false);
    });
}

#[test]
fn two_pages_whose_wakes_are_left_to_another_thread_serve_two_writers() {
    explore(|| {
        let w = World::new(3, 0);
        let a = {
            let w = w.clone();
            thread::spawn(move || w.writer(1))
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || w.writer(2))
        };
        // (the first page's wake is a thread of its own; the second page's wake is made here, while the first may not have run yet)
        let d = w.clean_deferred(true);
        w.clean_deferred(false);
        a.join().unwrap();
        b.join().unwrap();
        d.map(|d| d.join().unwrap());
        w.check(2, 0, true);
    });
}

/// A VMO that ends with the count staying above 0 and no room coming owes each writer linked one wake; a woken writer that finds no room links again **at the back** and sleeps, and is not woken for the
/// same credit again (no storm: the wakes are no more than the writers linked at each of the two credits, the ending and the last page's), and the writer that waits still ends (the last page empties the
/// count: one is served by its room, the other finds QUOTA).
#[test]
fn an_ending_credit_with_the_count_above_0_wakes_each_writer_once() {
    explore(|| {
        let w = World::new(2, 0);
        let a = {
            let w = w.clone();
            thread::spawn(move || w.writer(1))
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || w.writer(2))
        };
        let d = w.end_deferred(true);
        w.clean();
        a.join().unwrap();
        b.join().unwrap();
        d.map(|d| d.join().unwrap());
        w.check(1, 1, false);
        assert!(
            w.woken.load(Ordering::SeqCst) <= 4,
            "at most the two writers for each of the two credits"
        );
    });
}
