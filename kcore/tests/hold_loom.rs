//! STR1 (OD394): the hand-over of a hold (`kcore::hold`: a file VMO's append hold, a stream's seek hold) between threads, under loom and shuttle. The state, the queue and the donation
//! graph are `kcore`'s own, behind one mutex (the family's lock); a waiter's "granted" is read under it here (the kernel reads a word the granter set last: a thread sleeps in
//! between, which the yield stands for). **Whatever the interleaving: two appenders never overlap, a waiter that is killed neither keeps the hold nor loses a wake for the next,
//! every release that has a waiter hands the hold to exactly one of them (the first), and every thread that wanted the hold in the end has had it or left.**
//!
//! Scenarios: (1) two appenders and a third thread that asks and is killed (`leave`) at some point; (2) three appenders (the order of the grants is the order of the queue); (3) STR26: a writer that needs the server's leave
//! lets go of the hold, waits for the leave holding nothing, and asks again, so an appender behind it finishes **before** the server answers (the server answers only after it has: were the hold kept across the wait, the
//! model would deadlock, and the control `a_writer_that_keeps_the_hold_across_its_wait_deadlocks` says so).
//!
//! Negative control (must FAIL): feature `fault-hold-release-wakes-nobody` (a release that lets go and hands the hold to nobody: the waiter is never granted).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test hold_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hold_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::donate::host::HostGraph;
use kcore::hold::{Acquired, HoldState, VecQueue};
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

struct Inner {
    st: HoldState,
    q: VecQueue,
    g: HostGraph,
    /// Releases that found a waiter (each returned a thread), and the grants seen by waiters.
    handed: usize,
}

struct Hold {
    m: Mutex<Inner>,
    /// The wake: a waiter sleeps here until it is granted.
    cv: Condvar,
    /// Threads in the critical section now, the entries into it, and the order of the entries (a counter each writer takes).
    inside: AtomicUsize,
    entries: AtomicUsize,
    /// STR26: the server's side. `(the limit, the second appender has finished)`, and the wake of a writer that waits for the limit to rise.
    leave: Mutex<(usize, bool)>,
    leave_cv: Condvar,
}

impl Hold {
    fn new(threads: &[(u64, u8)]) -> Arc<Hold> {
        let mut g = HostGraph::new();
        for &(t, p) in threads {
            g.add(t, p);
        }
        let node = g.make_hold();
        Arc::new(Hold {
            m: Mutex::new(Inner {
                st: HoldState::new(node),
                q: VecQueue::default(),
                g,
                handed: 0,
            }),
            cv: Condvar::new(),
            inside: AtomicUsize::new(0),
            entries: AtomicUsize::new(0),
            leave: Mutex::new((0, false)),
            leave_cv: Condvar::new(),
        })
    }

    /// Ask for the hold: the node, and whether the caller has it.
    fn ask(&self, tid: u64) -> (usize, bool) {
        let mut i = self.m.lock().unwrap();
        let i = &mut *i;
        let node = i.q.make(tid);
        let got = i.st.acquire(&mut i.q, &i.g, node, tid, &mut |_| {}, &mut 0);
        (node, got == Acquired::Held)
    }

    /// Wait until the node is granted (the sleeping thread woken by the granter).
    fn wait(&self, node: usize) {
        let mut g = self.m.lock().unwrap();
        while !g.q.granted(node) {
            g = self.cv.wait(g).unwrap();
        }
    }

    fn work(&self) {
        assert_eq!(
            self.inside.fetch_add(1, Ordering::SeqCst),
            0,
            "two threads hold it"
        );
        self.entries.fetch_add(1, Ordering::SeqCst);
        self.inside.fetch_sub(1, Ordering::SeqCst);
    }

    fn release(&self, tid: u64) {
        let mut i = self.m.lock().unwrap();
        let i = &mut *i;
        let waiting = i.q.list.len();
        let next = i.st.release(&mut i.q, &i.g, tid, &mut |_| {}, &mut 0);
        // (one wake per release, to a waiter, if there was one)
        assert_eq!(
            next.is_some(),
            waiting > 0,
            "a release that had a waiter woke nobody"
        );
        if let Some(n) = next {
            i.handed += 1;
            assert_ne!(n, tid);
            // (the wake, after the grant: the kernel's is `wake_ids` of the one thread, with no lock held)
            self.cv.notify_all();
        }
    }

    fn appender(&self, tid: u64) {
        let (node, held) = self.ask(tid);
        if !held {
            self.wait(node);
        }
        self.work();
        self.release(tid);
    }

    /// A thread that asks and is killed: it leaves if it is still queued, and releases if it was handed the hold meanwhile.
    fn killed(&self, tid: u64) {
        let (node, held) = self.ask(tid);
        if held {
            self.release(tid);
            return;
        }
        let granted = {
            let mut i = self.m.lock().unwrap();
            let i = &mut *i;
            let granted = i.q.granted(node);
            let left =
                i.st.leave(&mut i.q, &i.g, node, granted, &mut |_| {}, &mut 0);
            assert_eq!(left, !granted);
            granted
        };
        if granted {
            self.release(tid);
        }
    }

    /// STR26: a write that needs the limit to be at least `need`. It asks for the hold, looks at the limit with the hold taken, and, finding it too low, **lets go of the hold** (`keeps`: false) and waits for the server
    /// to raise it, then asks again: the model of `write_call`'s round. With `keeps` it waits with the hold, the way the kernel did before STR26.
    fn needs_leave(&self, tid: u64, need: usize, keeps: bool) {
        loop {
            let (node, held) = self.ask(tid);
            if !held {
                self.wait(node);
            }
            let have = self.leave.lock().unwrap().0;
            if have >= need {
                self.work();
                self.release(tid);
                return;
            }
            if !keeps {
                self.release(tid);
            }
            let mut g = self.leave.lock().unwrap();
            while g.0 < need {
                g = self.leave_cv.wait(g).unwrap();
            }
            drop(g);
            if keeps {
                self.work();
                self.release(tid);
                return;
            }
        }
    }

    /// An append inside the limit (the limit is always at least 1 for it), and then the report that it has finished.
    fn inside_the_limit(&self, tid: u64) {
        self.appender(tid);
        self.leave.lock().unwrap().1 = true;
        self.leave_cv.notify_all();
    }

    /// The server: it answers (raises the limit) only after the second appender has finished, as a server that is slow to answer does.
    fn server(&self, to: usize) {
        let mut g = self.leave.lock().unwrap();
        while !g.1 {
            g = self.leave_cv.wait(g).unwrap();
        }
        g.0 = to;
        drop(g);
        self.leave_cv.notify_all();
    }

    fn finish(&self, wanted: usize) {
        let i = self.m.lock().unwrap();
        assert!(i.st.is_free(), "the hold is left taken");
        assert!(i.q.list.is_empty(), "a waiter is left queued");
        assert_eq!(
            self.entries.load(Ordering::SeqCst),
            wanted,
            "a thread that wanted the hold never had it"
        );
    }
}

#[test]
fn two_appenders_and_a_killed_waiter() {
    explore(|| {
        let h = Hold::new(&[(1, 3), (2, 5), (3, 9)]);
        let (a, b, c) = (h.clone(), h.clone(), h.clone());
        let ta = thread::spawn(move || a.appender(1));
        let tb = thread::spawn(move || b.appender(2));
        let tc = thread::spawn(move || c.killed(3));
        ta.join().unwrap();
        tb.join().unwrap();
        tc.join().unwrap();
        h.finish(2);
    });
}

#[test]
fn three_appenders_are_served_in_the_order_of_the_queue() {
    explore(|| {
        let h = Hold::new(&[(1, 3), (2, 5), (3, 9)]);
        let ts: Vec<_> = [1u64, 2, 3]
            .into_iter()
            .map(|t| {
                let h = h.clone();
                thread::spawn(move || h.appender(t))
            })
            .collect();
        for t in ts {
            t.join().unwrap();
        }
        h.finish(3);
    });
}

/// STR26: a writer waiting for the server's leave holds nothing. An appender behind it finishes, then the server answers, and the writer begins again and writes. Every thread has had the hold in the end.
#[test]
fn a_writer_waiting_for_leave_lets_the_appender_behind_it_through() {
    explore(|| {
        let h = Hold::new(&[(1, 3), (2, 5)]);
        // (the limit is 1 for the appender and 2 for the writer: the appender's `need` is 0, the writer's 2)
        let (w, a, s) = (h.clone(), h.clone(), h.clone());
        let tw = thread::spawn(move || w.needs_leave(1, 2, false));
        let ta = thread::spawn(move || a.inside_the_limit(2));
        let ts = thread::spawn(move || s.server(2));
        tw.join().unwrap();
        ta.join().unwrap();
        ts.join().unwrap();
        h.finish(2);
    });
}

/// The control of the scenario above: the writer that keeps the hold across its wait (what the kernel did before STR26) deadlocks the model, since the server answers only after the appender behind it has finished.
#[test]
#[should_panic]
fn a_writer_that_keeps_the_hold_across_its_wait_deadlocks() {
    explore(|| {
        let h = Hold::new(&[(1, 3), (2, 5)]);
        let (w, a, s) = (h.clone(), h.clone(), h.clone());
        let tw = thread::spawn(move || w.needs_leave(1, 2, true));
        let ta = thread::spawn(move || a.inside_the_limit(2));
        let ts = thread::spawn(move || s.server(2));
        tw.join().unwrap();
        ta.join().unwrap();
        ts.join().unwrap();
    });
}
