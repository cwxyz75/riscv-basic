//! The timer table under shuttle (OF1): the tick reads the hints **without** the object lock and takes it only when a timer is due, and a hart's expiry,
//! another hart's set and cancel, and the close of the timer's last handle all run under that one lock. What must hold in every interleaving:
//!
//! * an arming that completed before the tick's lock-free look is **seen** by it (no lost expiry: the hint is published under the lock before it is let go);
//! * expiry against cancel: whichever order, a cancel that comes last leaves no signal and no count, and an expiry that comes after a cancel fires nothing;
//! * expiry against close: an expiry never names a timer whose close completed before it, a closed timer is in no queue, and the table audits clean.
//!
//! Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test timer_concurrency --target-dir target/shuttle
#![cfg(shuttle)]

use kcore::object::ObjId;
use kcore::sync::{AtomicBool, AtomicU64, Ordering};
use kcore::timer::{Hints, Spec, TimerSet, BATCH};

#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Mutex},
    thread,
};

const SPEC: Spec = Spec {
    clock: 0,
    deadline: 10,
    period: 0,
    slack: Some(0),
};

struct State {
    t: TimerSet,
    closed: bool,
    fired: usize,
}

fn setup() -> (Arc<Mutex<State>>, &'static Hints, u32) {
    let hints: &'static Hints = Box::leak(Box::new(Hints::new(2)));
    let mut t = TimerSet::new();
    t.set_harts(2).unwrap();
    t.set_hints(hints);
    let s = t.alloc(0, 0).unwrap();
    t.bind(s, ObjId::from_words([7, 0]).unwrap());
    (
        Arc::new(Mutex::new(State {
            t,
            closed: false,
            fired: 0,
        })),
        hints,
        s,
    )
}

/// The tick as the kernel runs it: one lock-free look at the hint, and the lock only when something is due.
fn tick(st: &Arc<Mutex<State>>, hints: &Hints, hart: usize, now: u64) {
    if !hints.due(hart, now) {
        return;
    }
    let mut g = st.lock().unwrap();
    let mut out = [None; BATCH];
    let n = g.t.expire(hart, now, &mut out);
    assert!(
        n == 0 || !g.closed,
        "an expiry named a timer after its close completed"
    );
    g.fired += n;
}

/// An arming that finished is seen by a tick that begins after it: the flag is set after the lock is let go, so the tick that reads it set has the
/// hint the arming published.
fn arming_is_seen_by_the_lock_free_look() {
    let (st, hints, s) = setup();
    let done = Arc::new(AtomicBool::new(false));
    let (st2, done2) = (st.clone(), done.clone());
    let setter = thread::spawn(move || {
        {
            let mut g = st2.lock().unwrap();
            g.t.set(s, 0, 0, SPEC);
        }
        done2.store(true, Ordering::SeqCst);
    });
    if done.load(Ordering::SeqCst) {
        assert!(
            hints.due(0, 20),
            "an arming that completed is not seen by the tick"
        );
    }
    setter.join().unwrap();
    assert!(hints.due(0, 20));
    tick(&st, hints, 0, 20);
    let g = st.lock().unwrap();
    assert!(g.t.signaled(s));
    assert_eq!(g.fired, 1);
    g.t.audit().unwrap();
}

/// A cancel runs against an expiry: if the cancel is last the timer is quiet; an expiry that follows a cancel fires nothing.
fn expiry_races_cancel() {
    let (st, hints, s) = setup();
    st.lock().unwrap().t.set(s, 0, 0, SPEC);
    let st2 = st.clone();
    let canceller = thread::spawn(move || {
        let mut g = st2.lock().unwrap();
        g.t.cancel(s);
    });
    tick(&st, hints, 0, 20);
    canceller.join().unwrap();
    let mut g = st.lock().unwrap();
    assert!(
        !g.t.signaled(s),
        "a cancel that came last left the signal up"
    );
    assert_eq!(g.t.take(s, 20), (0, false), "and the count");
    assert!(g.fired <= 1);
    g.t.audit().unwrap();
    drop(g);
    tick(&st, hints, 0, 30);
    assert!(st.lock().unwrap().fired <= 1, "a cancelled timer fired");
}

/// A close runs against an expiry: the expiry never names the timer after the close, and the timer is in no queue afterwards.
fn expiry_races_close() {
    let (st, hints, s) = setup();
    st.lock().unwrap().t.set(s, 0, 0, SPEC);
    let st2 = st.clone();
    let closer = thread::spawn(move || {
        let mut g = st2.lock().unwrap();
        g.t.destroy(s);
        g.closed = true;
    });
    tick(&st, hints, 0, 20);
    closer.join().unwrap();
    let mut g = st.lock().unwrap();
    assert_eq!(g.t.live(), 0);
    assert_eq!(g.t.homed(0), 0, "a closed timer is in no queue");
    let mut out = [None; BATCH];
    assert_eq!(g.t.expire(0, 100, &mut out), 0);
    g.t.audit().unwrap();
    assert!(!hints.due(0, 100), "a closed timer leaves a hint behind");
}

/// A timer re-armed on the other hart while the first hart ticks: it fires on the hart it was last armed on, exactly once.
fn rehoming_races_expiry() {
    let (st, hints, s) = setup();
    st.lock().unwrap().t.set(s, 0, 0, SPEC);
    let st2 = st.clone();
    let mover = thread::spawn(move || {
        let mut g = st2.lock().unwrap();
        g.t.set(s, 1, 0, SPEC);
    });
    tick(&st, hints, 0, 20);
    mover.join().unwrap();
    tick(&st, hints, 1, 20);
    let g = st.lock().unwrap();
    // the set cleared whatever the first tick fired: the last arming (hart 1) is what fires
    assert!(g.t.signaled(s));
    assert_eq!(g.t.hart_of(s), Some(1));
    g.t.audit().unwrap();
}

#[cfg(shuttle)]
#[test]
fn shuttle_arming_is_seen() {
    shuttle::check_random(arming_is_seen_by_the_lock_free_look, 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_expiry_races_cancel() {
    shuttle::check_random(expiry_races_cancel, 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_expiry_races_close() {
    shuttle::check_random(expiry_races_close, 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_rehoming_races_expiry() {
    shuttle::check_random(rehoming_races_expiry, 3000);
}

// ---- the interleavings the one object lock does not settle (OF1 review, OF2) ----
//
// The tests above put the whole table behind one mutex, which is what the kernel's object lock is, and the lock-free `Hints` beside it. What the lock does not
// order is what happens *around* it: the harts that tick, the scheduler that moves a CPU clock with no lock of the table's, and a set that races both. These run
// the callers as threads of their own (two ticking harts, a setter, a canceller, a mover, a closer, the scheduler) and ask for the outcomes that must hold in
// every interleaving.

/// Every hart ticks at once while one timer is re-armed on each hart and cancelled: whatever the order, the timer fires at most once per arming that was not
/// cancelled after it, the table audits clean, and no hint outlives a closed timer.
fn two_harts_tick_while_the_timer_moves_and_closes() {
    let (st, hints, s) = setup();
    st.lock().unwrap().t.set(s, 0, 0, SPEC);
    let mover = {
        let st = st.clone();
        thread::spawn(move || {
            let mut g = st.lock().unwrap();
            // (a handle that was closed is no handle: the call never reaches the table)
            if !g.closed {
                g.t.set(s, 1, 0, SPEC);
            }
        })
    };
    let h0 = {
        let st = st.clone();
        thread::spawn(move || tick(&st, hints, 0, 20))
    };
    let h1 = {
        let st = st.clone();
        thread::spawn(move || tick(&st, hints, 1, 20))
    };
    let closer = {
        let st = st.clone();
        thread::spawn(move || {
            let mut g = st.lock().unwrap();
            g.t.destroy(s);
            g.closed = true;
        })
    };
    for h in [mover, h0, h1, closer] {
        h.join().unwrap();
    }
    let g = st.lock().unwrap();
    assert!(g.fired <= 2, "{} expiries for two armings", g.fired);
    assert_eq!(g.t.live(), 0);
    assert_eq!(
        g.t.homed(0) + g.t.homed(1),
        0,
        "a closed timer is in a queue"
    );
    g.t.audit().unwrap();
    assert!(
        !hints.due(0, u64::MAX / 2) && !hints.due(1, u64::MAX / 2),
        "a closed timer leaves a hint"
    );
}

#[cfg(shuttle)]
#[test]
fn shuttle_two_harts_tick_while_the_timer_moves_and_closes() {
    shuttle::check_random(two_harts_tick_while_the_timer_moves_and_closes, 5000);
}

/// A scheduler stand-in: the CPU time of one thread (moved by the "hart" with no lock of the table's) and the alarm the table gave it.
struct Sched {
    cpu: AtomicU64,
    alarm: AtomicU64,
    /// The hart's hit flag: a charge (or the alarm's store, as `HartRq::set_cpu_alarm` does) found the clock at the alarm.
    hit: AtomicBool,
}

impl kcore::cpuclock::CpuSource for Sched {
    fn sync(&self) {}
    fn thread_cpu(&self, _tid: u64) -> Option<u64> {
        Some(self.cpu.load(Ordering::SeqCst))
    }
    fn process_cpu(&self, _tag: kcore::cpuclock::ClockTag) -> Option<u64> {
        None
    }
    fn thread_alarm(&self, _tid: u64, at: u64) {
        self.alarm.store(at, Ordering::SeqCst);
        kcore::sync::fence(Ordering::SeqCst);
        if self.cpu.load(Ordering::SeqCst) >= at {
            self.hit.store(true, Ordering::SeqCst);
        }
    }
    fn process_alarm(&self, _tag: kcore::cpuclock::ClockTag, _at: u64) {}
}

/// A CPU timer is set while the thread it names runs on and the hart's charge looks for the alarm: either the set sees the deadline reached (it fires in the call)
/// or the charge sees the alarm (it raises the hit, and the tick that follows fires it). A deadline crossed and lost to both is the failure.
fn a_set_races_the_charge_of_the_thread() {
    let sched: &'static Sched = Box::leak(Box::new(Sched {
        cpu: AtomicU64::new(0),
        alarm: AtomicU64::new(u64::MAX),
        hit: AtomicBool::new(false),
    }));
    let hints: &'static Hints = Box::leak(Box::new(Hints::new(1)));
    let mut t = TimerSet::new();
    t.set_harts(1).unwrap();
    t.set_hints(hints);
    t.set_cpu_source(sched);
    let s = t.alloc(0, 0).unwrap();
    t.bind(s, ObjId::from_words([9, 0]).unwrap());
    let st = Arc::new(Mutex::new(State {
        t,
        closed: false,
        fired: 0,
    }));
    let hart = {
        thread::spawn(move || {
            // the thread runs for 150 ns, then the charge reads the alarm
            sched.cpu.store(150, Ordering::SeqCst);
            kcore::sync::fence(Ordering::SeqCst);
            if sched.cpu.load(Ordering::SeqCst) >= sched.alarm.load(Ordering::SeqCst) {
                sched.hit.store(true, Ordering::SeqCst);
            }
        })
    };
    let spec = Spec {
        clock: abi::timer::CLOCK_THREAD_CPU,
        deadline: 100,
        period: 0,
        slack: Some(0),
    };
    st.lock()
        .unwrap()
        .t
        .set_cpu(s, spec, kcore::timer::CpuSubject::Thread(1))
        .unwrap();
    hart.join().unwrap();
    let mut g = st.lock().unwrap();
    if sched.hit.load(Ordering::SeqCst) {
        let mut out = [None; BATCH];
        g.t.expire_cpu(&mut out);
    }
    assert!(
        g.t.signaled(s),
        "the thread ran past the deadline and neither the set nor the charge noticed"
    );
    g.t.audit().unwrap();
}

#[cfg(shuttle)]
#[test]
fn shuttle_a_set_races_the_charge_of_the_thread() {
    shuttle::check_random(a_set_races_the_charge_of_the_thread, 5000);
}
