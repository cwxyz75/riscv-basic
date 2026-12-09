//! MLK1 (OD344): the protocol that stops every other hart for the frame ledger's audit (`kcore::quiesce::Gate`, the kernel's `quiesce`) under the
//! concurrency checkers. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test quiesce_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test quiesce_concurrency
//! (`make os-models-loom` and `make os-models-shuttle-runs`, and the negative control `fault-quiesce-no-wait`
//! under each). Without either cfg this file is empty.
//!
//! The model: a hart is a thread. It takes its messages only at an **interrupt point** (where the kernel's hart has interrupts on, outside every section),
//! and between two such points it may be in a **section** (`in_section`: the kernel's frame operation or memory section, interrupts off). The invariant
//! (Q1): while a hart is stopping the others (between `begin` and `end`), no other online hart is in a section, and none enters one. A hart that has
//! finished goes offline (it is no longer waited for). Two harts stop the others (the audit and the idle loop's audit, racing) while a third works.
#![cfg(any(loom, shuttle))]

use kcore::quiesce::Gate;
use kcore::sync::{AtomicBool, AtomicU64, Ordering};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

struct World {
    harts: usize,
    gate: Gate,
    pending: Vec<AtomicBool>,
    acks: Vec<AtomicU64>,
    in_section: Vec<AtomicBool>,
    online: Vec<AtomicBool>,
}

fn world(harts: usize) -> Arc<World> {
    let v = |f: fn() -> bool| (0..harts).map(|_| AtomicBool::new(f())).collect::<Vec<_>>();
    Arc::new(World {
        harts,
        gate: Gate::new(),
        pending: v(|| false),
        acks: (0..harts).map(|_| AtomicU64::new(0)).collect(),
        in_section: v(|| false),
        online: v(|| true),
    })
}

impl World {
    /// Where hart `h` takes an interrupt: a message waiting is taken and the hart stops while the hold lasts.
    fn interrupt_point(&self, h: usize) {
        if self.pending[h].swap(false, Ordering::SeqCst) {
            self.gate.park(&self.acks[h]);
        }
    }
    /// A section of hart `h`: interrupts off, nothing stops it half way.
    fn section(&self, h: usize) {
        self.in_section[h].store(true, Ordering::SeqCst);
        thread::yield_now();
        self.in_section[h].store(false, Ordering::SeqCst);
    }
    /// Hart `h` stops the others, checks Q1, lets them go.
    fn stop_and_read(&self, h: usize) {
        self.gate.begin(
            h,
            self.harts,
            &|i| &self.acks[i],
            &|i| self.online[i].load(Ordering::SeqCst),
            &|i| self.pending[i].store(true, Ordering::SeqCst),
            &|_, _| {},
        );
        for _ in 0..2 {
            for i in (0..self.harts).filter(|&i| i != h) {
                assert!(
                    !self.in_section[i].load(Ordering::SeqCst),
                    "Q1: hart {i} is in a section while hart {h} has stopped the others"
                );
            }
            thread::yield_now();
        }
        self.gate.end();
    }
}

/// Two harts stop the others while a third works (three harts: the one the stoppers' hold and generation races are about).
#[cfg(shuttle)]
fn two_stoppers_and_a_worker() {
    let w = world(3);
    let mut hs = Vec::new();
    for h in 0..2 {
        let w = w.clone();
        hs.push(thread::spawn(move || {
            for _ in 0..2 {
                w.interrupt_point(h);
                w.stop_and_read(h);
            }
            w.interrupt_point(h);
            w.online[h].store(false, Ordering::SeqCst);
        }));
    }
    {
        let w = w.clone();
        hs.push(thread::spawn(move || {
            for _ in 0..4 {
                w.interrupt_point(2);
                w.section(2);
            }
            w.online[2].store(false, Ordering::SeqCst);
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
}

/// One hart stops the others while another works.
fn a_stopper_and_a_worker() {
    let w = world(2);
    let a = {
        let w = w.clone();
        thread::spawn(move || {
            w.stop_and_read(0);
            w.online[0].store(false, Ordering::SeqCst);
        })
    };
    let b = {
        let w = w.clone();
        thread::spawn(move || {
            for _ in 0..2 {
                w.interrupt_point(1);
                w.section(1);
            }
            w.online[1].store(false, Ordering::SeqCst);
        })
    };
    a.join().unwrap();
    b.join().unwrap();
}

/// Two harts stop the others in turn (each is the other's target, and waits for the right inside `begin`).
fn two_stoppers() {
    let w = world(2);
    let mut hs = Vec::new();
    for h in 0..2 {
        let w = w.clone();
        hs.push(thread::spawn(move || {
            w.interrupt_point(h);
            w.stop_and_read(h);
            w.online[h].store(false, Ordering::SeqCst);
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
}

/// One stopper and a hart that comes online while it works (`park_if_held`): the late hart is in no section while the others are stopped.
fn a_hart_comes_online_meanwhile() {
    let w = world(2);
    w.online[1].store(false, Ordering::SeqCst);
    let a = {
        let w = w.clone();
        thread::spawn(move || {
            w.stop_and_read(0);
            w.online[0].store(false, Ordering::SeqCst);
        })
    };
    let c = {
        let w = w.clone();
        thread::spawn(move || {
            w.online[1].store(true, Ordering::SeqCst);
            w.gate.park_if_held(&w.acks[1]);
            w.section(1);
            w.online[1].store(false, Ordering::SeqCst);
        })
    };
    a.join().unwrap();
    c.join().unwrap();
}

#[cfg(loom)]
fn check(f: fn()) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(2);
    b.max_branches = 200_000;
    b.check(f);
}

#[cfg(shuttle)]
fn check(f: fn()) {
    shuttle::check_random(f, 20000);
}

/// A fixed seed, so a run (and the negative control's) does not depend on the luck of the draw: the three-hart race of the hold and the generation is
/// found by about a million random schedules, so that test has a million and a half.
#[cfg(shuttle)]
fn check_long(f: fn()) {
    use shuttle::scheduler::RandomScheduler;
    let runner = shuttle::Runner::new(
        RandomScheduler::new_from_seed(SEED, LONG_RUNS),
        shuttle::Config::default(),
    );
    runner.run(f);
}

#[cfg(shuttle)]
const SEED: u64 = 1;
#[cfg(shuttle)]
const LONG_RUNS: usize = 1_500_000;

#[cfg(shuttle)]
#[test]
fn two_stoppers_and_a_worker_never_meet_a_hart_in_a_section() {
    check_long(two_stoppers_and_a_worker);
}

#[test]
fn a_stopper_never_meets_a_hart_in_a_section() {
    check(a_stopper_and_a_worker);
}

#[test]
fn two_stoppers_take_turns() {
    check(two_stoppers);
}

#[test]
fn a_hart_that_comes_online_meanwhile_stops_itself() {
    check(a_hart_comes_online_meanwhile);
}
