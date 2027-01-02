//! TTB3 (P17 of LA6, closed): `thread_interrupt` against a sleeper, under the concurrency checkers. The interrupt flag is **one atomic in the thread's own user part**
//! (no count of interrupted threads to reorder): the interrupter stores it (`Release`) and then wakes the thread by id; the sleeper (the quiet futex sleep, a
//! blocked wait) prepares its park word **before** it looks at the flag (PK1), so either it sees the flag and does not sleep, or its park word says Prepared when
//! the wake arrives and the wake counts (the pair is a store-buffering one, so each side has a `SeqCst` fence between its two accesses). The interrupt is never lost: the sleeper's wait always ends, and it takes the flag (`swap(false, Acquire)`).
//!
//! The negative control wakes **before** it stores the flag (the order the global count's mirror could be seen in): the wake finds the sleeper Idle or has its
//! effect before the flag is there, the sleeper looks at the flag, finds it clear, blocks, and nothing wakes it again: the checkers must catch it.
//! The second drops the fence between the store and the wake, which loom alone must catch.
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test thread_flags_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test thread_flags_concurrency
#![cfg(any(loom, shuttle))]

use kcore::park::Park;
use kcore::sync::{AtomicBool, AtomicU32, Ordering};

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
    /// Store the flag, then wake.
    Right,
    /// Negative control: wake, then store the flag.
    WakeBeforeStore,
    /// Negative control: store the flag and wake with no fence between (the store-buffering pair may both miss: the wake finds the sleeper Idle, and the sleeper's
    /// look finds the flag clear).
    NoFence,
}

const RUNNING: u32 = 0;
const BLOCKED: u32 = 1;
const RUNNABLE: u32 = 2;

struct World {
    /// The thread's own interrupt flag (its user part's `interrupt`).
    flag: AtomicBool,
    park: Park,
    /// The sleeper's scheduler state, under `rq`.
    state: AtomicU32,
    rq: Mutex<()>,
    switched: Condvar,
    /// The interrupter has finished (after its wake).
    done: AtomicBool,
    /// The order of the `SeqCst` fences: loom does not model a `SeqCst` fence, so each is a take and release of this lock, which orders the fences of the two
    /// sides in one total order and makes what precedes one visible to what follows the next (what a `SeqCst` fence gives).
    sc: Mutex<()>,
    v: Variant,
}

/// A `SeqCst` fence (see `World::sc`).
fn sc_fence(w: &World) {
    drop(w.sc.lock().unwrap());
}

/// The sleeper: the quiet futex sleep (`wait_deadline_futex_quiet`): prepare, look at the flag (`ready`), block under the run-queue lock unless a wake came.
fn sleeper(w: Arc<World>) -> bool {
    w.park.prepare();
    // (the pair is a store-buffering one: the sleeper stores the park word and then looks at the flag, the interrupter stores the flag and then reads the park
    // word (its compare-and-swap). A `SeqCst` fence sits between the two accesses of each side, so they cannot both miss each other)
    sc_fence(&w);
    if w.flag.load(Ordering::Acquire) {
        w.park.cancel();
        return w.flag.swap(false, Ordering::Acquire);
    }
    let blocked = {
        let _g = w.rq.lock().unwrap();
        if w.park.take_notified() {
            false
        } else {
            thread::yield_now(); // (inside the critical section: the waker's step d takes the same lock)
            w.state.store(BLOCKED, Ordering::SeqCst);
            true
        }
    };
    if blocked {
        let mut g = w.rq.lock().unwrap();
        while w.state.load(Ordering::SeqCst) == BLOCKED {
            assert!(
                !w.done.load(Ordering::SeqCst),
                "P17: the interrupt was lost, the sleeper is blocked after the interrupter finished"
            );
            g = w.switched.wait(g).unwrap();
        }
        w.state.store(RUNNING, Ordering::SeqCst);
    }
    w.park.cancel();
    // the call reports INTERRUPTED if it takes the flag (the wake may also be a timeout's: not in this model)
    w.flag.swap(false, Ordering::Acquire)
}

/// `wake_id`: the park word's notify, and under the run-queue lock make a blocked thread runnable.
fn wake(w: &World) {
    if w.park.notify() {
        let _g = w.rq.lock().unwrap();
        if w.state.load(Ordering::SeqCst) == BLOCKED {
            w.state.store(RUNNABLE, Ordering::SeqCst);
            w.switched.notify_all();
        }
    }
}

fn interrupter(w: Arc<World>) {
    if w.v == Variant::WakeBeforeStore {
        wake(&w);
        w.flag.store(true, Ordering::Release);
    } else {
        w.flag.store(true, Ordering::Release);
        if w.v != Variant::NoFence {
            sc_fence(&w);
        }
        wake(&w);
    }
    let _g = w.rq.lock().unwrap();
    w.done.store(true, Ordering::SeqCst);
    w.switched.notify_all();
}

fn model(v: Variant) {
    let w = Arc::new(World {
        flag: AtomicBool::new(false),
        park: Park::new(),
        state: AtomicU32::new(RUNNING),
        rq: Mutex::new(()),
        switched: Condvar::new(),
        done: AtomicBool::new(false),
        sc: Mutex::new(()),
        v,
    });
    let s = {
        let w = w.clone();
        thread::spawn(move || sleeper(w))
    };
    let i = {
        let w = w.clone();
        thread::spawn(move || interrupter(w))
    };
    let took = s.join().unwrap();
    i.join().unwrap();
    // the sleeper's wait ended, and either it took the flag, or (a wake that came after it had left) the flag is still there for its next wait: never lost
    assert!(
        took || w.flag.load(Ordering::Acquire),
        "P17: the flag was neither taken nor left ({:?})",
        (w.park.state(), w.state.load(Ordering::SeqCst))
    );
    assert_eq!(w.state.load(Ordering::SeqCst), RUNNING);
}

fn explore(v: Variant) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(move || model(v));
    }
    #[cfg(shuttle)]
    shuttle::check_random(move || model(v), 5000);
}

fn is_caught(v: Variant) -> bool {
    match std::panic::catch_unwind(move || explore(v)) {
        Ok(()) => false,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            // (loom reports the blocked sleeper as a deadlock when the assertion is not what ends the run first)
            msg.contains("P17") || msg.to_lowercase().contains("deadlock")
        }
    }
}

#[test]
fn an_interrupt_stored_then_woken_is_never_lost() {
    explore(Variant::Right);
}

#[test]
fn waking_before_storing_the_flag_is_caught() {
    assert!(is_caught(Variant::WakeBeforeStore));
}

// A missing fence shows only where memory is weaker than sequential consistency. Shuttle's is not, so under it this variant is correct code: loom's alone.
#[test]
#[cfg_attr(
    shuttle,
    ignore = "shuttle is sequentially consistent: it cannot see a missing fence"
)]
fn storing_and_waking_with_no_fence_between_is_caught() {
    assert!(is_caught(Variant::NoFence));
}
