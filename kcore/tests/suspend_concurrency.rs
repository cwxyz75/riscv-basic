//! SGN1: `thread_suspend` (either count), `thread_interrupt` and a condition's wake racing at a thread's wait head, under the concurrency checkers. The
//! sleeper does what `thread::wait_at` does: at the head it looks at its counts under its `THREAD` lock and records a stop (`Suspend::blocks`), prepares its
//! park word, **looks at the counts again** (`suspend_unrecorded`), then at its interrupt flag and condition, and sleeps. The suspender counts under
//! `THREAD` and wakes by id for the anywhere count only. So a plain suspend is never slept through unrecorded, an interrupt and a wake end the wait, and
//! an `AT_USER` suspend alone leaves the sleeper asleep and costs it no round of the loop.
//!
//! The negative control looks at the counts after the sleep is committed (no look between the preparation and the sleep): a suspend between the head's
//! look and the preparation wakes a thread that is not prepared yet, and the thread sleeps with a stop it never records.
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test suspend_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test suspend_concurrency
#![cfg(any(loom, shuttle))]

use kcore::park::Park;
use kcore::suspend::Suspend;
use kcore::sync::{AtomicBool, Ordering};

#[cfg(loom)]
use loom::{
    sync::{Arc, Condvar, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Condvar, Mutex},
    thread,
};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Variant {
    Right,
    /// Negative control: the look at the counts is made after the sleep is committed, where it can no longer stop the thread going to sleep.
    LookAfterCommit,
}

/// What the other thread does to the sleeper.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Racer {
    Suspend,
    SuspendAtUser,
    Interrupt,
    Wake,
}

struct Sched {
    blocked: bool,
    /// The racers that have finished, and how many there are.
    done: u32,
    racers: u32,
}

struct World {
    /// The thread's `THREAD` lock and what it guards.
    thread: Mutex<Suspend>,
    park: Park,
    rq: Mutex<Sched>,
    switched: Condvar,
    interrupt: AtomicBool,
    condition: AtomicBool,
    /// The order of the `SeqCst` fences (loom does not model one): a take and release of this lock.
    sc: Mutex<()>,
    v: Variant,
}

fn sc_fence(w: &World) {
    drop(w.sc.lock().unwrap());
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    /// The stop is recorded (SUSPENDED is up): the thread sleeps until resumed.
    Held,
    Interrupted,
    Woken,
    /// The racers finished and the thread is asleep with nothing left to end the sleep.
    Asleep,
}

fn sleeper(w: &World) -> End {
    // (a round for each event and one for a spurious wake: more is a spin)
    for _round in 0..4 {
        // the head of the wait: the stop is recorded under `THREAD`
        {
            let mut s = w.thread.lock().unwrap();
            if s.may_block() {
                s.blocks();
                return End::Held;
            }
        }
        w.park.prepare();
        sc_fence(w);
        if w.v == Variant::Right && w.thread.lock().unwrap().head_pending() {
            w.park.cancel();
            continue;
        }
        if w.interrupt.load(Ordering::Acquire) {
            w.park.cancel();
            return End::Interrupted;
        }
        if w.condition.load(Ordering::Acquire) {
            w.park.cancel();
            return End::Woken;
        }
        let mut g = w.rq.lock().unwrap();
        if !w.park.take_notified() {
            g.blocked = true;
            while g.blocked {
                if g.done == g.racers {
                    return End::Asleep;
                }
                g = w.switched.wait(g).unwrap();
            }
        }
        drop(g);
        w.park.cancel();
    }
    panic!("SGN1: the sleeper spins at the head of its wait");
}

/// `wake_id`.
fn wake(w: &World) {
    if w.park.notify() {
        let mut g = w.rq.lock().unwrap();
        g.blocked = false;
        w.switched.notify_all();
    }
}

fn racer(w: &World, r: Racer) {
    match r {
        Racer::Suspend | Racer::SuspendAtUser => {
            let at_user = r == Racer::SuspendAtUser;
            assert!(w.thread.lock().unwrap().suspend(at_user));
            sc_fence(w);
            if !at_user {
                wake(w);
            }
        }
        Racer::Interrupt => {
            w.interrupt.store(true, Ordering::Release);
            sc_fence(w);
            wake(w);
        }
        Racer::Wake => {
            w.condition.store(true, Ordering::Release);
            sc_fence(w);
            wake(w);
        }
    }
    w.rq.lock().unwrap().done += 1;
    w.switched.notify_all();
}

/// The sleeper against `racers`, each on its own thread; its wait must end as one of `want`.
fn model(v: Variant, racers: &[Racer], want: &[End]) {
    let w = Arc::new(World {
        thread: Mutex::new(Suspend::new()),
        park: Park::new(),
        rq: Mutex::new(Sched {
            blocked: false,
            done: 0,
            racers: racers.len() as u32,
        }),
        switched: Condvar::new(),
        interrupt: AtomicBool::new(false),
        condition: AtomicBool::new(false),
        sc: Mutex::new(()),
        v,
    });
    let ts: Vec<_> = racers
        .iter()
        .map(|&r| {
            let w = w.clone();
            thread::spawn(move || racer(&w, r))
        })
        .collect();
    let end = sleeper(&w);
    for t in ts {
        t.join().unwrap();
    }
    assert!(
        want.contains(&end),
        "SGN1: {racers:?} at the wait head ended {end:?}"
    );
}

fn explore(preemptions: usize, f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(preemptions);
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        let _ = preemptions;
        shuttle::check_random(f, 5000);
    }
}

#[test]
fn each_of_a_suspend_an_interrupt_and_a_wake_at_a_wait_head_is_seen() {
    for (r, want) in [
        (Racer::Suspend, End::Held),
        (Racer::SuspendAtUser, End::Asleep),
        (Racer::Interrupt, End::Interrupted),
        (Racer::Wake, End::Woken),
    ] {
        explore(3, move || model(Variant::Right, &[r], &[want]));
    }
}

/// All at once: the wait always ends, and only a lone `AT_USER` suspend leaves it asleep.
#[test]
fn a_suspend_an_interrupt_and_a_wake_racing_at_a_wait_head_end_the_wait() {
    explore(2, || {
        model(
            Variant::Right,
            &[Racer::Suspend, Racer::Interrupt, Racer::Wake],
            &[End::Held, End::Interrupted, End::Woken],
        )
    });
    explore(2, || {
        model(
            Variant::Right,
            &[Racer::SuspendAtUser, Racer::Interrupt],
            &[End::Interrupted],
        )
    });
}

#[test]
fn looking_at_the_count_after_the_sleep_is_committed_is_caught() {
    let caught = std::panic::catch_unwind(|| {
        explore(3, || {
            model(Variant::LookAfterCommit, &[Racer::Suspend], &[End::Held])
        });
    });
    let payload = caught.expect_err("SGN1: the control was not caught");
    let msg = payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default();
    assert!(msg.contains("SGN1"), "caught for another reason: {msg}");
}
