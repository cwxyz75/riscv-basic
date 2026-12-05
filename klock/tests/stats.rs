//! KSC1: the per-class lock-take counters. A sequence of takes, contended ones among them, gives exact counts per class.
#![cfg(not(any(loom, shuttle)))]
use klock::stats::{class_of, Counts, HartStats, CLASSES};
use klock::{Class, Machine, Spin};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

thread_local! {
    /// This OS thread's "hart": its counters.
    static STATS: HartStats = const { HartStats::new() };
    static IRQ: RefCell<bool> = const { RefCell::new(true) };
}
/// The test machine's clock: every reading is one later than the last, so a wait that looked twice has a nonzero length.
static CLOCK: AtomicU64 = AtomicU64::new(1);
/// How many times any thread has spun in `relax`.
static SPINS: AtomicUsize = AtomicUsize::new(0);

struct Host;
impl Machine for Host {
    fn irq_save() -> bool {
        IRQ.with(|i| i.replace(false))
    }
    fn irq_restore(was: bool) {
        IRQ.with(|i| *i.borrow_mut() = was);
    }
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
        CLOCK.fetch_add(1, Ordering::SeqCst)
    }
    fn counted(class: Class, contended: bool, waited: u64) {
        STATS.with(|s| s.record(class, contended, waited));
    }
}

fn mine(class: Class) -> Counts {
    STATS.with(|s| s.get(class))
}

#[test]
fn takes_are_counted_exactly_per_class() {
    let a: Spin<(), Host> = Spin::new(Class::Jobs, 0, ());
    let b: Spin<(), Host> = Spin::new(Class::Rq, 3, ());
    let b2: Spin<(), Host> = Spin::new(Class::Rq, 4, ());
    for _ in 0..3 {
        drop(a.lock());
    }
    // a try_lock that gets the lock is a take; one that does not is not
    {
        let _g = a.try_lock().expect("free");
        assert!(a.try_lock().is_none());
    }
    {
        let _x = b.lock();
        let _y = b2.lock(); // (two of the class at once, ascending: two takes, instances do not split the count)
    }
    assert_eq!(
        mine(Class::Jobs),
        Counts {
            takes: 4,
            contended: 0,
            waited: 0
        }
    );
    assert_eq!(
        mine(Class::Rq),
        Counts {
            takes: 2,
            contended: 0,
            waited: 0
        }
    );
    for c in Class::ALL {
        if c != Class::Jobs && c != Class::Rq {
            assert_eq!(mine(c), Counts::default(), "{c:?} was never taken");
        }
    }
}

#[test]
fn a_take_that_waits_is_contended_and_timed() {
    static L: Spin<(), Host> = Spin::new(Class::Pi, 0, ());
    let held = L.lock();
    let before = SPINS.load(Ordering::SeqCst);
    let waiter = std::thread::spawn(|| {
        drop(L.lock()); // (waits for the main thread's guard)
        (mine(Class::Pi), mine(Class::Jobs))
    });
    // the waiter has looked at the held lock at least once
    while SPINS.load(Ordering::SeqCst) == before {
        std::thread::yield_now();
    }
    drop(held);
    let (pi, jobs) = waiter.join().unwrap();
    assert_eq!((pi.takes, pi.contended), (1, 1), "one take, and it waited");
    assert!(pi.waited > 0, "its wait was timed: {pi:?}");
    assert_eq!(jobs, Counts::default());
    // the main thread's own take was uncontended
    assert_eq!(
        mine(Class::Pi),
        Counts {
            takes: 1,
            contended: 0,
            waited: 0
        }
    );
}

#[test]
fn class_numbers_round_trip() {
    for (i, c) in Class::ALL.into_iter().enumerate() {
        assert_eq!(class_of(i as u64 + 1), Some(c));
    }
    assert_eq!(class_of(0), None);
    assert_eq!(class_of(CLASSES as u64 + 1), None);
    assert_eq!(class_of(u64::MAX), None);
}
