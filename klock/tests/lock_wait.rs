//! LOCKWAIT (SCHED-SMP-SPEC 3.12, B2): the longest wait for a lock of each class. One "hart" holds a lock for a known time (the clock moves
//! only when the test moves it) while another takes it: the longest wait recorded for that class is at least that time, and the other
//! classes' figures are untouched.
#![cfg(not(any(loom, shuttle)))]
use klock::stats::Longest;
use klock::{Class, Machine, Spin};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

static CLOCK: AtomicU64 = AtomicU64::new(1);
static SPINS: AtomicUsize = AtomicUsize::new(0);
static LONGEST: Longest = Longest::new();

struct Host;
impl Machine for Host {
    fn irq_save() -> bool {
        true
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        thread_local!(static ME: usize = NEXT.fetch_add(1, Ordering::Relaxed));
        ME.with(|m| *m)
    }
    fn relax() {
        SPINS.fetch_add(1, Ordering::SeqCst);
        std::thread::yield_now();
    }
    fn acquired(_: Class, _: u32) {}
    fn released(_: Class, _: u32) {}
    fn cycles() -> u64 {
        CLOCK.load(Ordering::SeqCst)
    }
    fn counted(class: Class, contended: bool, waited: u64) {
        if contended {
            LONGEST.record(class, waited);
        }
    }
}

/// Another thread takes `lock` while this one holds it for `time` clock units after the taker started waiting.
fn waited_for(lock: &'static Spin<(), Host>, time: u64) {
    let held = lock.lock();
    let before = SPINS.load(Ordering::SeqCst);
    let taker = std::thread::spawn(move || drop(lock.lock()));
    // (`relax` comes after the wait's first clock reading, so the whole of `time` is inside the wait)
    while SPINS.load(Ordering::SeqCst) == before {
        std::thread::yield_now();
    }
    CLOCK.fetch_add(time, Ordering::SeqCst);
    drop(held);
    taker.join().unwrap();
}

/// One test: the clock, the spin count and the figures are the file's.
#[test]
fn the_longest_wait_is_kept_per_class() {
    static OBJ: Spin<(), Host> = Spin::new(Class::Obj, 1, ());
    static RQ: Spin<(), Host> = Spin::new(Class::Rq, 1, ());
    drop(RQ.lock()); // (an uncontended take records nothing)
    for c in Class::ALL {
        assert_eq!(LONGEST.get(c), 0, "{c:?}");
    }
    waited_for(&OBJ, 1000);
    assert!(LONGEST.get(Class::Obj) >= 1000);
    for c in Class::ALL.into_iter().filter(|c| *c != Class::Obj) {
        assert_eq!(LONGEST.get(c), 0, "{c:?} was not waited for");
    }
    waited_for(&OBJ, 400);
    assert_eq!(
        LONGEST.get(Class::Obj),
        1000,
        "a shorter wait lowers nothing"
    );
    waited_for(&RQ, 300);
    assert_eq!(LONGEST.get(Class::Rq), 300);
    waited_for(&OBJ, 2000);
    assert_eq!(LONGEST.get(Class::Obj), 2000);
    assert_eq!(LONGEST.get(Class::Rq), 300);
    LONGEST.reset();
    for c in Class::ALL {
        assert_eq!(LONGEST.get(c), 0, "{c:?} after the reset");
    }
}
