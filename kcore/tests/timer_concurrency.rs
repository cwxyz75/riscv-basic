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
use kcore::sync::{AtomicBool, Ordering};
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
    let hints: &'static Hints = Box::leak(Box::new(Hints::new()));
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
