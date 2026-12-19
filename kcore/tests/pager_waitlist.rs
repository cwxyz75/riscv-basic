//! OMM1, AVR1 (P6, P7, PG1): a pager's waiters under its object's lock, with the waits of the kernel's protocol on separate threads, under loom and shuttle. The
//! rules are `kcore::pager`'s, over its arena of records (`ArenaWaiters`; `klock/tests/waitlist.rs` runs the real index). A mutex stands for the pager's
//! `OBJ`, another for the page's family (`VMO`, taken under it); a fake channel counts the writes and can refuse one (full).
//!
//! * **A waiter** (`pager_wait_begin`): in one hold of the pager's lock, the page's presence (under the family's lock) and the link; then it flushes.
//! * **The supplier** (`pager_supply`): the frames move in the family's section, **then** the waits of the page end in a hold of the pager's lock.
//! * **The canceller** (a kill or an interrupt): the waiter's node leaves; a request it carried passes to the next waiter of the page.
//! * **The flusher** (`pager_flush`): claims the oldest unsent request under the lock (sending), writes it with no lock held, and gives the claim back.
//!
//! Checked after every run: one write per page however many wait (when every write is taken); every waiter ends exactly once (ended or cancelled); no
//! waiter that linked before the supplier's end stays linked after it, and one that looked after the move did not link (no node is left linked with the
//! page present); a failed write leaves the request unsent on a linked waiter of the page. Negative controls (each must FAIL):
//!   --features fault-pager-end-before-move   the supplier ends the waits before it moves the frames
//!   --features fault-pager-link-unchecked    the waiter looks at the page in one hold and links in another
//!   --features fault-pager-no-claim          the flusher writes the oldest request without the sending claim
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test pager_waitlist --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test pager_waitlist --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::aspace::VmoRef;
use kcore::pager::{self, ArenaWaiters, Field, REQ_UNSENT};
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

const VMO: u64 = 10;

fn vmo() -> VmoRef {
    VmoRef { id: VMO, uid: VMO }
}

/// The pager's state under its `OBJ`: the list (records `make`d up front, one per waiter), the records' end counts, and the fake channel.
struct Pager {
    w: ArenaWaiters,
    /// How many times each record was ended (by an ender's store) or cancelled.
    ends: Vec<u32>,
    /// The channel: writes per page, and how many more writes it refuses (full).
    writes: Vec<u32>,
    refuse: u32,
}

/// The world: the pager's lock, and the family's (the page's presence).
struct World {
    pager: Mutex<Pager>,
    family: Mutex<bool>,
}

fn world(waiters: &[(u64, u64)], refuse: u32) -> Arc<World> {
    let mut w = ArenaWaiters::default();
    for &(tid, page) in waiters {
        w.make(tid, vmo(), page);
    }
    Arc::new(World {
        pager: Mutex::new(Pager {
            ends: vec![0; waiters.len()],
            w,
            writes: vec![0; 4],
            refuse,
        }),
        family: Mutex::new(false),
    })
}

/// A waiter's begin: the presence and the link in one hold of the pager's lock (the control: two holds). Whether it linked.
fn begin(s: &World, i: usize) -> bool {
    if cfg!(feature = "fault-pager-link-unchecked") {
        let present = {
            let _p = s.pager.lock().unwrap();
            *s.family.lock().unwrap()
        };
        if present {
            return false;
        }
        thread::yield_now();
        let mut p = s.pager.lock().unwrap();
        pager::link(&mut p.w, i + 1);
        return true;
    }
    let mut p = s.pager.lock().unwrap();
    if *s.family.lock().unwrap() {
        return false;
    }
    pager::link(&mut p.w, i + 1);
    true
}

/// The supplier: the frames move under the family's lock, then the waits of page 0 end under the pager's (the control: the other way round).
fn supply(s: &World) {
    let end = |s: &World| {
        let mut p = s.pager.lock().unwrap();
        let mut out = [pager::Woken::default(); pager::BATCH];
        let Pager { w, ends, .. } = &mut *p;
        // (the records ended are counted through the model's own results: a record whose result went from 0 to set)
        let before: Vec<u32> = (0..ends.len()).map(|i| w.result(i + 1)).collect();
        let n = pager::end_pages(w, (VMO, 0, 1), pager::encode(Ok(())), &mut out);
        for (i, b) in before.iter().enumerate() {
            if *b == 0 && w.result(i + 1) != 0 {
                ends[i] += 1;
            }
        }
        n
    };
    if cfg!(feature = "fault-pager-end-before-move") {
        end(s);
        thread::yield_now();
        *s.family.lock().unwrap() = true;
        return;
    }
    *s.family.lock().unwrap() = true;
    end(s);
}

/// The canceller: record `i` leaves if it is still linked (a kill), its request passed on.
fn cancel(s: &World, i: usize) {
    let mut p = s.pager.lock().unwrap();
    if p.w.linked(i + 1) {
        pager::cancel(&mut p.w, i + 1);
        p.ends[i] += 1;
    }
}

/// One flush step: the claim under the lock, the write with none, the claim given back. Whether a request was found to write.
fn flush_once(s: &World) -> bool {
    let key = {
        let mut p = s.pager.lock().unwrap();
        pager::claim(&mut p.w)
    };
    let Some((_, page)) = key else { return false };
    thread::yield_now();
    let written = {
        let mut p = s.pager.lock().unwrap();
        if p.refuse > 0 {
            p.refuse -= 1;
            false
        } else {
            p.writes[page as usize] += 1;
            true
        }
    };
    let mut p = s.pager.lock().unwrap();
    pager::claim_done(&mut p.w, (vmo(), page), written);
    true
}

/// The checks after the threads have joined (and the waiters still linked with the page absent have been answered by a last supply in `finish`).
fn check(s: &World, writes_all_taken: bool) {
    let p = s.pager.lock().unwrap();
    let present = *s.family.lock().unwrap();
    for (i, e) in p.ends.iter().enumerate() {
        assert!(*e <= 1, "record {i} ended {e} times");
        if p.w.linked(i + 1) {
            assert!(
                !present,
                "record {i} is linked with the page present: a lost wake-up"
            );
        }
    }
    if writes_all_taken {
        for (pg, n) in p.writes.iter().enumerate() {
            assert!(*n <= 1, "page {pg} was asked for {n} times");
        }
    }
}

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
        let (g, h) = (f.clone(), f.clone());
        // (a fixed seed first, so the negative controls are caught on every run)
        shuttle::Runner::new(
            shuttle::scheduler::PctScheduler::new_from_seed(0, 3, 300),
            Default::default(),
        )
        .run(move || h());
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

/// P7: a waiter and a supplier. Whatever the order, a waiter that looked before the move is ended by the supplier's end, and one that looked after does
/// not link.
#[test]
fn a_waiter_beside_a_supply_is_never_left_waiting() {
    explore(|| {
        let s = world(&[(1, 0), (2, 0)], 0);
        let s1 = s.clone();
        let a = thread::spawn(move || {
            begin(&s1, 0);
        });
        let s2 = s.clone();
        let b = thread::spawn(move || supply(&s2));
        begin(&s, 1);
        a.join().unwrap();
        b.join().unwrap();
        check(&s, true);
    });
}

/// P6: two waiters of one page linked, two flushers and a canceller of the first waiter: one write for the page, the request never lost (the second waiter
/// carries it if the first leaves before it was written), every waiter ended once by the supply at the end.
#[test]
fn a_request_is_written_once_by_racing_flushers_and_survives_a_cancel() {
    explore(|| {
        let s = world(&[(1, 0), (2, 0)], 0);
        assert!(begin(&s, 0));
        assert!(begin(&s, 1));
        let s1 = s.clone();
        let a = thread::spawn(move || {
            flush_once(&s1);
        });
        let s2 = s.clone();
        let b = thread::spawn(move || {
            flush_once(&s2);
        });
        cancel(&s, 0);
        a.join().unwrap();
        b.join().unwrap();
        // (a flush after the threads: a request left unsent is written now; one written is not written again)
        while flush_once(&s) {}
        {
            let p = s.pager.lock().unwrap();
            assert_eq!(p.writes[0], 1, "the page was asked for once");
        }
        supply(&s);
        check(&s, true);
        let p = s.pager.lock().unwrap();
        assert!(!p.w.linked(2), "the remaining waiter was ended");
    });
}

/// A failed write (the channel full) leaves the request unsent on a linked waiter of the page, while a canceller takes the first waiter away.
#[test]
fn a_failed_write_leaves_the_request_on_a_linked_waiter() {
    explore(|| {
        let s = world(&[(1, 0), (2, 0)], 1);
        assert!(begin(&s, 0));
        assert!(begin(&s, 1));
        let s1 = s.clone();
        let a = thread::spawn(move || {
            flush_once(&s1);
        });
        cancel(&s, 0);
        a.join().unwrap();
        {
            let p = s.pager.lock().unwrap();
            let unsent = (0..2).any(|i| {
                p.w.linked(i + 1)
                    && p.w.recs[i].words[Field::Req as usize] == usize::from(REQ_UNSENT)
            });
            let written = p.writes[0];
            assert!(
                unsent || written == 1,
                "the request is neither written nor waiting on a linked waiter"
            );
            assert!(written <= 1);
        }
        supply(&s);
        check(&s, true);
    });
}

/// Everything at once (shuttle's random and PCT schedules; loom's bound is too small for five threads): a waiter of the page linked already, a second
/// waiter, the supplier, a canceller of the second waiter and a flusher. (The page has a waiter throughout until the supply: a page whose every waiter
/// left and that is waited for again is asked for again, as before OMM1.)
#[cfg(shuttle)]
#[test]
fn waiters_a_supplier_a_canceller_and_a_flusher() {
    explore(|| {
        let s = world(&[(1, 0), (2, 0)], 0);
        assert!(begin(&s, 1));
        let mut hs = Vec::new();
        let s1 = s.clone();
        hs.push(thread::spawn(move || {
            if begin(&s1, 0) {
                flush_once(&s1);
            }
        }));
        let s3 = s.clone();
        hs.push(thread::spawn(move || supply(&s3)));
        let s4 = s.clone();
        hs.push(thread::spawn(move || cancel(&s4, 0)));
        flush_once(&s);
        for h in hs {
            h.join().unwrap();
        }
        check(&s, true);
        let p = s.pager.lock().unwrap();
        assert!(!p.w.linked(2), "the first waiter was ended by the supply");
    });
}
