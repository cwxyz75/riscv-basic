//! STR14 (D23 rule B): what a hold lends, under loom and shuttle, with **walks in flight**. A hold's state and its queue are under one mutex each (the family's lock), as in
//! `hold_loom.rs`; the donation graph is `kcore`'s own and **outside** every one of them: its walks take one node lock at a time and never the hold's mutex, which is the point of the
//! hold's node, so a walk of one thread's change runs between the steps of another's hand-over.
//!
//! Three races, each ending in the same state whatever the interleaving, which is compared with the reference (every thread's effective priority from its base and what is queued and
//! held, and `donate::audit`):
//! 1. `set_base` of a waiter that is not first, against the holder's release;
//! 2. a donation to a waiter that is not first, and its end, against that waiter's leave;
//! 3. X -> S -> W -> A -> H with X's edge ended (X leaves S) while H releases A. The release puts the hand-over's three edge operations between the steps of the walk of X's change
//!    through S, W and A.
//!
//! Negative control (must FAIL, loom and shuttle): feature `fault-hold-node-stale-retarget` (a hold node's edge ended and made again without a new generation, so a walk that read the old
//! edge writes into the old holder: race 3's walk).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test hold_prio_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hold_prio_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::donate::{self, host::HostGraph, Kind};
use kcore::hold::{HoldState, VecQueue};
use kcore::sched::Tid;
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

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

struct Hold {
    m: Mutex<(HoldState, VecQueue)>,
}

struct World {
    g: HostGraph,
    holds: Vec<Hold>,
}

impl World {
    fn new(prios: &[u8], holds: usize) -> Arc<World> {
        let mut g = HostGraph::new();
        for (i, &p) in prios.iter().enumerate() {
            g.add(i as Tid + 1, p);
        }
        let holds = (0..holds)
            .map(|_| Hold {
                m: Mutex::new((HoldState::new(g.make_hold()), VecQueue::default())),
            })
            .collect();
        Arc::new(World { g, holds })
    }

    /// Thread `t` asks for hold `h`: its queue node, and whether it has it.
    fn ask(&self, h: usize, t: Tid) -> (usize, bool) {
        let mut g = self.holds[h].m.lock().unwrap();
        let (st, q) = &mut *g;
        let id = q.make(t);
        let got = st.acquire(q, &self.g, id, t, &mut |_| {}, &mut 0);
        (id, got == kcore::hold::Acquired::Held)
    }

    fn release(&self, h: usize, t: Tid) -> Option<Tid> {
        let mut g = self.holds[h].m.lock().unwrap();
        let (st, q) = &mut *g;
        st.release(q, &self.g, t, &mut |_| {}, &mut 0)
    }

    fn leave(&self, h: usize, id: usize) -> bool {
        let mut g = self.holds[h].m.lock().unwrap();
        let (st, q) = &mut *g;
        let granted = q.granted(id);
        st.leave(q, &self.g, id, granted, &mut |_| {}, &mut 0)
    }

    fn eff(&self, t: Tid) -> u8 {
        donate::eff(&self.g, t).unwrap()
    }

    fn finish(&self, want: &[(Tid, u8)]) {
        self.g.audit().unwrap();
        for &(t, p) in want {
            assert_eq!(self.eff(t), p, "thread {t}");
        }
        for h in &self.holds {
            let g = h.m.lock().unwrap();
            g.0.audit(&g.1.waiting()).unwrap();
        }
    }
}

#[test]
fn a_set_base_of_a_waiter_behind_the_first_against_the_holders_release() {
    explore(|| {
        let w = World::new(&[5, 5, 5], 1);
        assert!(w.ask(0, 1).1);
        let _f = w.ask(0, 2);
        let _v = w.ask(0, 3);
        let (a, b) = (w.clone(), w.clone());
        let ta = thread::spawn(move || donate::set_base(&a.g, 3, 9, &mut |_| {}));
        let tb = thread::spawn(move || assert_eq!(b.release(0, 1), Some(2)));
        ta.join().unwrap();
        tb.join().unwrap();
        // 2 has the hold and is lent 3's priority; 1 is let go of
        w.finish(&[(1, 5), (2, 9), (3, 9)]);
    });
}

#[test]
fn a_donation_to_a_waiter_behind_the_first_and_its_end_against_that_waiters_leave() {
    explore(|| {
        let w = World::new(&[5, 5, 5, 40], 1);
        assert!(w.ask(0, 1).1);
        let _f = w.ask(0, 2);
        let (v, _) = w.ask(0, 3);
        let (a, b) = (w.clone(), w.clone());
        let ta = thread::spawn(move || {
            // 4 calls 3: lends it 40 for the call, and the call ends
            let _ = donate::donate(&a.g, (4, 3), Kind::Call, &mut |_| {});
            donate::revoke(&a.g, 4, &mut |_| {});
        });
        let tb = thread::spawn(move || assert!(b.leave(0, v)));
        ta.join().unwrap();
        tb.join().unwrap();
        w.finish(&[(1, 5), (2, 5), (3, 5), (4, 40)]);
    });
}

#[test]
fn a_chain_through_two_holds_with_its_head_ended_against_the_release_of_the_second() {
    explore(|| {
        // 1 (H) has A; 3 (W) has S, and waits for A; 4 (X) waits for S: X -> S -> W -> A -> H
        let w = World::new(&[5, 5, 5, 40], 2);
        assert!(w.ask(0, 1).1);
        assert!(w.ask(1, 3).1);
        let _wa = w.ask(0, 3);
        let (x, _) = w.ask(1, 4);
        w.g.audit().unwrap();
        assert_eq!(w.eff(1), 40);
        let (a, b) = (w.clone(), w.clone());
        let ta = thread::spawn(move || assert!(a.leave(1, x)));
        let tb = thread::spawn(move || assert_eq!(b.release(0, 1), Some(3)));
        ta.join().unwrap();
        tb.join().unwrap();
        // X is gone from S and H has let go of A: W has both, and nobody lends to anybody
        w.finish(&[(1, 5), (2, 5), (3, 5), (4, 40)]);
    });
}
