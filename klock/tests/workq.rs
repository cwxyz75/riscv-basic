//! The queue of deferred work (ODV1): `klock::workq`'s intrusive items, once-only guard, batches in queue order, re-queue from inside a run, and the
//! completion list, under loom and shuttle (the model checkers), and on the host under Miri (a heap item whose `run` frees it).
//!
//! Checked:
//! * **No work is lost.** A producer stores its work (a counter) and then queues the item; the item's `run` takes the work. Two producers queue three
//!   items (one of them twice, and one again from inside its own run) while a consumer takes and runs; at the end, after a last drain, no item has work left,
//!   and no item ran more often than it was queued (an item on the list twice would run twice).
//! * **A second queue of a queued item is a no-op**, and a batch runs in the order of the pushes (host tests below, and a model with one producer).
//! * **The completion list**: a waiter's node is `woken` only after its finisher has copied what it needs; a finisher takes every node once.
//! * **Miri finds no use of an item after its run frees it** (`a_run_that_frees_its_item`), and no use of a stack node after its owner leaves.
//!
//! Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test workq --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test workq --target-dir target/shuttle
//!   cargo +nightly miri test -p klock --test workq
//! and, for each negative control (each must FAIL; `make os-models-loom`, `make os-models-shuttle`):
//!   --features fault-workq-idle-after-run   the state is cleared after `run`, so a queue made during the run is a no-op and its work is lost
//!   --features fault-workq-no-guard         the guard is looked at and set in two steps, so two producers put an item on the list twice
use kcore::sync::{AtomicBool, AtomicUsize, Ordering};
use klock::workq::{CompletionNode, Item, Queue, Unit, Waiters};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};
#[cfg(not(any(loom, shuttle)))]
use std::{sync::Arc, thread};

/// An item with the work it stands for: `work` counts what producers stored, `run` takes all of it.
#[repr(C)]
struct Rec {
    item: Item,
    work: AtomicUsize,
    runs: AtomicUsize,
    /// Queue it again from inside the next run (once).
    again: AtomicBool,
    /// The queue it is on (an address; set before the threads start).
    q: AtomicUsize,
}

fn run_rec(it: *const Item) -> Unit {
    // SAFETY: every item's word here is the address of its `Rec`, set when the fixture was built, and the fixture outlives every thread.
    let rec = unsafe { &*((*it).arg() as *const Rec) };
    let _ = rec.work.swap(0, Ordering::AcqRel);
    rec.runs.fetch_add(1, Ordering::AcqRel);
    if rec.again.swap(false, Ordering::AcqRel) {
        rec.work.fetch_add(1, Ordering::AcqRel);
        // SAFETY: the item is alive (the fixture outlives every thread).
        let q = unsafe { &*(rec.q.load(Ordering::Acquire) as *const Queue) };
        let _ = unsafe { q.queue(&rec.item) };
    }
    Unit::Done
}

fn rec(q: &Queue) -> Rec {
    Rec {
        item: Item::new(run_rec),
        work: AtomicUsize::new(0),
        runs: AtomicUsize::new(0),
        again: AtomicBool::new(false),
        q: AtomicUsize::new(q as *const Queue as usize),
    }
}

/// A producer's step: store the work, then queue. True if the queue put it on the list.
fn give(q: &Queue, r: &Rec) -> bool {
    r.work.fetch_add(1, Ordering::AcqRel);
    // SAFETY: the record outlives the queue's use (the fixture is joined first).
    unsafe { q.queue(&r.item) }
}

/// The last drain, by the consumer with no producer left: bounded, so an item on the list twice fails here and does not loop.
fn drain(q: &Queue) -> usize {
    let mut n = 0usize;
    loop {
        let mut b = q.take_all();
        if b.is_empty() {
            return n;
        }
        while b.run_next().is_some() {
            n += 1;
            assert!(
                n < 64,
                "a drain that does not end: an item is on the list twice"
            );
        }
    }
}

struct Fixture {
    q: Queue,
    a: Rec,
    b: Rec,
    c: Rec,
}

impl Fixture {
    fn new() -> Arc<Fixture> {
        // (the records hold the queue's address: the fixture is built in place, in its Arc, before any thread starts)
        let q = Queue::new();
        let a = rec(&q);
        let b = rec(&q);
        let c = rec(&q);
        let f = Arc::new(Fixture { q, a, b, c });
        let addr = &f.q as *const Queue as usize;
        for r in [&f.a, &f.b, &f.c] {
            r.q.store(addr, Ordering::Release);
            r.item.set_arg(r as *const Rec as usize);
        }
        f
    }
}

fn no_work_is_lost() {
    let f = Fixture::new();
    f.c.again.store(true, Ordering::Release);
    let p1 = {
        let f = f.clone();
        thread::spawn(move || {
            give(&f.q, &f.a);
            give(&f.q, &f.b);
        })
    };
    let p2 = {
        let f = f.clone();
        thread::spawn(move || {
            give(&f.q, &f.c);
            give(&f.q, &f.c);
            give(&f.q, &f.a);
        })
    };
    // (the consumer, concurrently: two takes)
    let cons = {
        let f = f.clone();
        thread::spawn(move || {
            for _ in 0..2 {
                let mut b = f.q.take_all();
                let mut n = 0;
                while b.run_next().is_some() {
                    n += 1;
                    assert!(n < 64, "a batch that does not end");
                }
            }
        })
    };
    p1.join().unwrap();
    p2.join().unwrap();
    cons.join().unwrap();
    drain(&f.q);
    for (name, r) in [("a", &f.a), ("b", &f.b), ("c", &f.c)] {
        assert_eq!(
            r.work.load(Ordering::Acquire),
            0,
            "item {name}: a queue was followed by no run that took its work"
        );
    }
    // (a runs at most as often as it was given: twice; b once; c: three queues, one of them from its own run)
    assert!(
        f.a.runs.load(Ordering::Acquire) <= 2,
        "a ran more often than it was queued"
    );
    assert!(
        f.b.runs.load(Ordering::Acquire) <= 1,
        "b ran more often than it was queued"
    );
    assert!(
        f.c.runs.load(Ordering::Acquire) <= 3,
        "c ran more often than it was queued"
    );
    assert!(f.a.runs.load(Ordering::Acquire) >= 1);
    assert!(f.b.runs.load(Ordering::Acquire) == 1);
    assert!(f.c.runs.load(Ordering::Acquire) >= 1);
    assert!(f.q.is_empty());
}

fn requeue_in_own_run() {
    let f = Fixture::new();
    f.a.again.store(true, Ordering::Release);
    let p = {
        let f = f.clone();
        thread::spawn(move || {
            give(&f.q, &f.a);
        })
    };
    let cons = {
        let f = f.clone();
        thread::spawn(move || {
            let mut b = f.q.take_all();
            while b.run_next().is_some() {}
        })
    };
    p.join().unwrap();
    cons.join().unwrap();
    drain(&f.q);
    assert_eq!(
        f.a.work.load(Ordering::Acquire),
        0,
        "the re-queue from inside the run was lost"
    );
    assert!(f.q.is_empty());
}

fn completion_model() {
    // a waiter's node on its own stack, a finisher that takes the list: the waiter leaves only after `woken`, and the finisher wakes the thread once
    let list = Arc::new(Waiters::new());
    let woke = Arc::new(AtomicUsize::new(0));
    let l2 = list.clone();
    let w2 = woke.clone();
    let waiter = thread::spawn(move || {
        let node = CompletionNode::new(7);
        // SAFETY: the node stays on this stack until `woken` reads true (the loop below).
        unsafe { l2.push(&node) };
        // (the waiter may also finish the list itself, as the kernel's leaving waiter does)
        let _ = l2.finish(|tid| {
            assert_eq!(tid, 7);
            w2.fetch_add(1, Ordering::AcqRel);
        });
        while !node.woken() {
            thread::yield_now();
        }
        // `node` is dropped here: a finisher that touched it after its `woken` store would be a use after the owner's stack frame went
    });
    let l3 = list.clone();
    let w3 = woke.clone();
    let finisher = thread::spawn(move || {
        let _ = l3.finish(|tid| {
            assert_eq!(tid, 7);
            w3.fetch_add(1, Ordering::AcqRel);
        });
    });
    waiter.join().unwrap();
    finisher.join().unwrap();
    assert_eq!(woke.load(Ordering::Acquire), 1, "the node was woken once");
    assert!(list.is_empty());
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most. Each seed is one schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
/// `check_random_with_seed(.., seed, 1)`. Without the fault they are a few more schedules of the search. A seed names a schedule of this model over
/// this code: when a change moves the schedules and a control is no longer caught (`scripts/neg_control.sh` says so), run the control's command
/// with the fault, take the new "failing seed" lines from its output and put them here.
#[cfg(shuttle)]
fn known_schedules(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    let f = std::sync::Arc::new(f);
    for &seed in seeds {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
}

#[cfg(any(loom, shuttle))]
fn explore(f: fn(), seeds: &[u64]) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(f);
        let _ = seeds;
    }
    #[cfg(shuttle)]
    {
        known_schedules(f, seeds);
        shuttle::check_pct(f, 5000, 3);
        shuttle::check_random(f, 5000);
    }
}

#[cfg(any(loom, shuttle))]
#[test]
fn producers_racing_a_consumer_lose_no_work() {
    // (`fault-workq-idle-after-run`, then `fault-workq-no-guard`)
    explore(
        no_work_is_lost,
        &[
            5767316777632865154,
            10992061456803631536,
            8143084795238164499,
            14981994027282392445,
        ],
    );
}

#[cfg(any(loom, shuttle))]
#[test]
fn a_queue_from_inside_the_run_is_not_lost() {
    explore(
        requeue_in_own_run,
        &[9457174225955301875, 16751002206760233779],
    ); // (`fault-workq-idle-after-run`)
}

#[cfg(any(loom, shuttle))]
#[test]
fn a_node_is_not_touched_after_its_owner_may_leave() {
    explore(completion_model, &[]);
}

// ---- the host runs (std threads; Miri) ---------------------------------------------------------------------------------------------

#[cfg(not(any(loom, shuttle)))]
mod host {
    use super::*;

    #[test]
    fn a_second_queue_of_a_queued_item_is_a_no_op() {
        let f = Fixture::new();
        assert!(give(&f.q, &f.a));
        assert!(!give(&f.q, &f.a), "queued already");
        assert_eq!(drain(&f.q), 1);
        assert_eq!(f.a.runs.load(Ordering::Acquire), 1);
        assert!(give(&f.q, &f.a), "idle again after the run");
    }

    /// A batch dropped with items left (a consumer that stopped part-way) puts them back: none stays QUEUED on no list.
    #[test]
    fn a_dropped_batch_puts_its_items_back() {
        let f = Fixture::new();
        assert!(give(&f.q, &f.a));
        assert!(give(&f.q, &f.b));
        {
            let mut batch = f.q.take_all();
            assert!(f.q.is_empty());
            assert!(batch.run_next().is_some(), "the first runs");
            // (dropped with the second still in it)
        }
        assert!(!f.q.is_empty(), "the rest is back on the queue");
        assert_eq!(drain(&f.q), 1);
        assert_eq!(f.a.runs.load(Ordering::Acquire), 1);
        assert_eq!(f.b.runs.load(Ordering::Acquire), 1);
        assert!(give(&f.q, &f.b), "idle again: queueable");
    }

    #[test]
    fn a_batch_runs_in_push_order() {
        let f = Fixture::new();
        let order = std::sync::Mutex::new(Vec::new());
        // (the order is read from the runs: each record's run counter is stamped with the global sequence at its run)
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        SEQ.store(0, std::sync::atomic::Ordering::SeqCst);
        #[repr(C)]
        struct Stamp {
            item: Item,
            at: std::sync::atomic::AtomicUsize,
        }
        fn run_stamp(it: *const Item) -> Unit {
            // SAFETY: the item's word is the address of its `Stamp`, set below.
            let s = unsafe { &*((*it).arg() as *const Stamp) };
            s.at.store(
                SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1,
                std::sync::atomic::Ordering::SeqCst,
            );
            Unit::Done
        }
        let mk = || Stamp {
            item: Item::new(run_stamp),
            at: std::sync::atomic::AtomicUsize::new(0),
        };
        let (x, y, z) = (mk(), mk(), mk());
        for st in [&x, &y, &z] {
            st.item.set_arg(st as *const Stamp as usize);
        }
        // SAFETY: the stamps outlive the drain below.
        unsafe {
            assert!(f.q.queue(&y.item));
            assert!(f.q.queue(&z.item));
            assert!(f.q.queue(&x.item));
        }
        drain(&f.q);
        let at = |s: &Stamp| s.at.load(std::sync::atomic::Ordering::SeqCst);
        order.lock().unwrap().push((at(&y), at(&z), at(&x)));
        assert_eq!(
            order.lock().unwrap()[0],
            (1, 2, 3),
            "y, z, x: the pushes' order"
        );
    }

    #[test]
    fn a_more_item_is_queued_again_after_the_batch() {
        #[repr(C)]
        struct Twice {
            item: Item,
            left: AtomicUsize,
        }
        fn run_twice(it: *const Item) -> Unit {
            // SAFETY: the item's word is the address of its `Twice`, set below.
            let t = unsafe { &*((*it).arg() as *const Twice) };
            if t.left.fetch_sub(1, Ordering::AcqRel) > 1 {
                Unit::More
            } else {
                Unit::Done
            }
        }
        let q = Queue::new();
        let t = Twice {
            item: Item::new(run_twice),
            left: AtomicUsize::new(3),
        };
        t.item.set_arg(&t as *const Twice as usize);
        // SAFETY: `t` outlives the drain.
        assert!(unsafe { q.queue(&t.item) });
        let mut b = q.take_all();
        assert_eq!(b.run_next(), Some(Unit::More));
        assert_eq!(
            b.run_next(),
            None,
            "the re-queued item waits for the next take"
        );
        assert!(!q.is_empty());
        assert_eq!(drain(&q), 2);
        assert_eq!(t.left.load(Ordering::Acquire), 0);
    }

    /// Miri: an item whose `run` frees it; the consumer must not touch it after.
    #[test]
    fn a_run_that_frees_its_item() {
        #[repr(C)]
        struct Heap {
            item: Item,
            freed: *const AtomicBool,
        }
        fn run_free(it: *const Item) -> Unit {
            // SAFETY: the item's word is the address of a boxed `Heap` made with `Box::into_raw` below, and nothing uses it after this run.
            let b = unsafe { Box::from_raw((*it).arg() as *mut Heap) };
            // SAFETY: `freed` points at a bool that outlives the run.
            unsafe { (*b.freed).store(true, Ordering::SeqCst) };
            drop(b);
            Unit::Done
        }
        let q = Queue::new();
        let freed = AtomicBool::new(false);
        let h = Box::into_raw(Box::new(Heap {
            item: Item::new(run_free),
            freed: &freed,
        }));
        // SAFETY: the box lives until its own run frees it, and is queued once.
        unsafe { (*h).item.set_arg(h as usize) };
        assert!(unsafe { q.queue(&(*h).item) });
        let mut b = q.take_all();
        assert_eq!(b.run_next(), Some(Unit::Done));
        assert!(freed.load(Ordering::SeqCst));
        assert!(b.run_next().is_none());
        assert!(q.is_empty());
    }

    #[test]
    fn a_threaded_run_of_the_model() {
        no_work_is_lost();
        requeue_in_own_run();
        completion_model();
    }
}
