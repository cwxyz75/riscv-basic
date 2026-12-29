//! No lost wakeup: the user-word check and the enqueue are one step under the key's bucket lock (L14: the futex
//! wake takes no big kernel lock), so a wake that follows a user store is never missed; and the sleeper prepares
//! to block *before* it looks at the table, so the wake that dequeues it after the look is not lost either; a
//! timeout and a kill race a wake and exactly one of them takes the sleeper out. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test futex_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test futex_concurrency
//! (`make os-test` does both). Without either cfg this file is empty.
#![cfg(any(loom, shuttle))]

use kcore::futex::{Arena, FutexNode, Futexes, Key, ALL_BITS};
use kcore::sync::{AtomicU32, Ordering};

#[cfg(loom)]
use loom::{
    sync::{Arc, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Mutex},
    thread,
};

const KEY: (u64, u64) = (1, 0x1000);

/// One bucket: its table under its lock, and the nodes of the threads that sleep in it (NR10: a sleeper is its thread's own node, made before the model's
/// threads run, and reached by the table through the arena).
struct Bucket {
    table: Mutex<Futexes>,
    arena: Arena,
}

impl Bucket {
    /// A bucket with a node for each thread of `tids`.
    fn new(tids: &[u64]) -> Arc<Bucket> {
        Arc::new(Bucket {
            table: Mutex::new(Futexes::new()),
            arena: Arena::of(tids.iter().copied()),
        })
    }
    fn node(&self, who: u64) -> &'static FutexNode {
        self.arena.get(who).unwrap()
    }
    /// The futex wait's enqueue (under the lock the caller holds).
    fn wait(&self, t: &mut Futexes, who: u64) {
        t.enqueue(&self.arena, Key::from(KEY), ALL_BITS, self.node(who));
    }
    fn wake(&self, count: u64) -> Vec<u64> {
        self.table
            .lock()
            .unwrap()
            .wake(&self.arena, Key::from(KEY), count)
    }
    fn len(&self) -> usize {
        self.table.lock().unwrap().len(&self.arena)
    }
    /// A sleeper gives up (a timeout, a kill): true if it was in the table.
    fn forget(&self, who: u64) -> bool {
        self.table
            .lock()
            .unwrap()
            .leave_node(&self.arena, self.node(who))
    }
    /// Is the sleeper still asleep: its node's state, which the one that ends the wait writes last (no lock: `FutexTable::still_queued`).
    fn contains(&self, who: u64) -> bool {
        self.node(who).is_queued()
    }
}

/// The waiter's side of `futex_wait`: under the lock, sleep only if the word still holds `expected`.
/// Returns true if it went to sleep (and must be woken).
fn wait_if_equal(b: &Bucket, word: &AtomicU32, expected: u32, who: u64) -> bool {
    let mut t = b.table.lock().unwrap();
    if word.load(Ordering::SeqCst) != expected {
        return false;
    }
    b.wait(&mut t, who);
    true
}

/// A user thread stores 1 then wakes; a waiter that saw 0 must always end up woken or never sleep.
fn store_then_wake_is_never_lost() {
    let table = Bucket::new(&[7]);
    let word = Arc::new(AtomicU32::new(0));
    let (t2, w2) = (table.clone(), word.clone());
    let waker = thread::spawn(move || {
        w2.store(1, Ordering::SeqCst); // user-mode store, no lock
        let woken = t2.wake(1); // the futex_wake syscall
        woken.len()
    });
    let slept = wait_if_equal(&table, &word, 0, 7);
    let woken = waker.join().unwrap();
    let still_asleep = table.contains(7);
    // either the waiter saw the store and never slept, or it slept and the wake found it
    if slept {
        assert_eq!(
            woken, 1,
            "the wake missed a sleeper that had slept before it"
        );
        assert!(!still_asleep);
    } else {
        assert_eq!(woken, 0);
        assert!(!still_asleep);
    }
}

/// Two sleepers, one wake of count 1: exactly one is woken (the older), the other still sleeps.
fn one_wake_wakes_one() {
    let table = Bucket::new(&[1, 2]);
    let word = Arc::new(AtomicU32::new(0));
    let hs: Vec<_> = [1u64, 2]
        .into_iter()
        .map(|who| {
            let (t, w) = (table.clone(), word.clone());
            thread::spawn(move || wait_if_equal(&t, &w, 0, who))
        })
        .collect();
    for h in hs {
        assert!(h.join().unwrap());
    }
    // whoever slept first is first in line: wake order follows arrival order
    assert_eq!(table.len(), 2);
    let woken = table.wake(1);
    assert_eq!(woken.len(), 1);
    assert_eq!(table.len(), 1);
    assert!(
        table.contains(1) != table.contains(2),
        "the one that is left is the one not woken"
    );
}

/// The parking state of one thread (SCHED-SMP-SPEC 3.7), reduced: idle, prepared (a wake counts), notified (a wake arrived while it
/// was prepared: the next block returns at once), blocked (asleep until a wake).
const IDLE: u32 = 0;
const PREPARED: u32 = 1;
const NOTIFIED: u32 = 2;
const BLOCKED: u32 = 3;

/// A wake of the thread: prepared becomes notified, blocked becomes idle (runnable); anything else is left alone.
fn notify(park: &AtomicU32) {
    // (the waker's compare-and-swap of the park word is a full barrier on the machine, after the store of the sleeper's state before it)
    kcore::sync::fence(Ordering::SeqCst);
    loop {
        let s = park.load(Ordering::SeqCst);
        let to = match s {
            PREPARED => NOTIFIED,
            BLOCKED => IDLE,
            _ => return,
        };
        if park
            .compare_exchange(s, to, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return;
        }
    }
}

/// The sleeper's wait loop as the kernel runs it (`wait_deadline_futex`): `prepare_first` is the order of the kernel (prepare, then look at
/// the table); false is the old order (look, then prepare), which only the big lock made safe. Returns whether it ended up asleep.
fn sleep_loop(table: &Bucket, park: &AtomicU32, who: u64, prepare_first: bool) -> bool {
    for _ in 0..4 {
        if prepare_first {
            park.store(PREPARED, Ordering::SeqCst);
            // (the sleeper's look is of the node's state, which no lock orders with the waker's store of it and its notification: the prepared state is made visible
            // before the look, as `Park::prepare` followed by the look must be on the real machine)
            kcore::sync::fence(Ordering::SeqCst);
        }
        let ready = !table.contains(who);
        if ready {
            park.store(IDLE, Ordering::SeqCst); // (`cancel_block_on`: nothing stays prepared)
            return false;
        }
        if !prepare_first {
            park.store(PREPARED, Ordering::SeqCst);
        }
        // the block: a notification that is waiting is consumed and the thread looks again
        if park.load(Ordering::SeqCst) == NOTIFIED {
            park.store(IDLE, Ordering::SeqCst);
            continue;
        }
        if park
            .compare_exchange(PREPARED, BLOCKED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return true;
        }
    }
    false
}

/// A waiter queues itself (the word still holds 0) and sleeps; a waker stores 1, dequeues it under the bucket lock and wakes it **after**
/// the dequeue. The waiter must never be left blocked with nobody to wake it.
fn prepared_waiter_is_never_left_blocked(prepare_first: bool) {
    let table = Bucket::new(&[7]);
    let word = Arc::new(AtomicU32::new(0));
    let park = Arc::new(AtomicU32::new(IDLE));
    let (t2, w2, p2) = (table.clone(), word.clone(), park.clone());
    let waker = thread::spawn(move || {
        w2.store(1, Ordering::SeqCst);
        let woken = t2.wake(1);
        if !woken.is_empty() {
            notify(&p2); // (the kernel does this with the bucket lock held: the dequeue is first either way)
        }
        woken.len()
    });
    let queued = wait_if_equal(&table, &word, 0, 7);
    let asleep = queued && sleep_loop(&table, &park, 7, prepare_first);
    let woken = waker.join().unwrap();
    if queued {
        assert_eq!(woken, 1, "the sleeper was in the table when the wake ran");
        assert!(
            !(asleep && park.load(Ordering::SeqCst) == BLOCKED),
            "the sleeper was dequeued and woken, and is still blocked: a lost wake"
        );
    }
}

/// A timeout (`forget`) races a wake: exactly one of them takes the sleeper out of the table.
fn timeout_and_wake_take_the_sleeper_once() {
    let table = Bucket::new(&[7]);
    {
        let mut t = table.table.lock().unwrap();
        table.wait(&mut t, 7);
    }
    let t2 = table.clone();
    let waker = thread::spawn(move || t2.wake(1).len());
    let timed_out = table.forget(7);
    let woken = waker.join().unwrap();
    assert_eq!(usize::from(timed_out) + woken, 1, "taken out once, by one");
    assert!(!table.contains(7));
    assert_eq!(table.len(), 0);
}

/// A kill (each thread of the process leaves the table as it is killed) races a wake: every sleeper leaves once, and a sleeper is reported by one of them.
fn kill_and_wake_take_each_sleeper_once() {
    let table = Bucket::new(&[7, 8]);
    for w in [7, 8] {
        let mut t = table.table.lock().unwrap();
        table.wait(&mut t, w);
    }
    let t2 = table.clone();
    let waker = thread::spawn(move || t2.wake(1));
    let killed: Vec<u64> = [7u64, 8].into_iter().filter(|&w| table.forget(w)).collect();
    let woken = waker.join().unwrap();
    let mut all: Vec<u64> = killed.into_iter().chain(woken).collect();
    all.sort();
    assert_eq!(
        all,
        [7, 8],
        "each sleeper reported once, by wake or by kill"
    );
    assert_eq!(table.len(), 0);
    assert!(!table.contains(7) && !table.contains(8));
}

#[cfg(loom)]
#[test]
fn loom_store_then_wake() {
    loom::model(store_then_wake_is_never_lost);
}
#[cfg(loom)]
#[test]
fn loom_one_wake_wakes_one() {
    loom::model(one_wake_wakes_one);
}
#[cfg(shuttle)]
#[test]
fn shuttle_store_then_wake() {
    shuttle::check_random(store_then_wake_is_never_lost, 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_one_wake_wakes_one() {
    shuttle::check_random(one_wake_wakes_one, 3000);
}

#[cfg(loom)]
#[test]
fn loom_prepare_first_never_loses_a_wake() {
    loom::model(|| prepared_waiter_is_never_left_blocked(true));
}
/// The negative control: the old order (look at the table, then prepare) loses the wake once the waker needs no big lock.
#[cfg(loom)]
#[test]
#[should_panic(expected = "a lost wake")]
fn loom_look_then_prepare_loses_a_wake() {
    loom::model(|| prepared_waiter_is_never_left_blocked(false));
}
#[cfg(loom)]
#[test]
fn loom_timeout_and_wake() {
    loom::model(timeout_and_wake_take_the_sleeper_once);
}
#[cfg(loom)]
#[test]
fn loom_kill_and_wake() {
    loom::model(kill_and_wake_take_each_sleeper_once);
}
#[cfg(shuttle)]
#[test]
fn shuttle_prepare_first_never_loses_a_wake() {
    shuttle::check_random(|| prepared_waiter_is_never_left_blocked(true), 3000);
}
#[cfg(shuttle)]
#[test]
#[should_panic(expected = "a lost wake")]
fn shuttle_look_then_prepare_loses_a_wake() {
    // (a wake that runs between the look and the prepare is many steps now that a sleeper is nodes and not a locked list: random scheduling meets it too rarely, and
    // PCT, which puts a few changes of thread at random places in a long run of steps, does)
    // (about 1 schedule in 400 loses the wake, fewer in the first ones of a search: 3,000 schedules missed it in 1 to 2 runs in 100, so it searches 50,000; a run that
    // finds it stops there)
    shuttle::check_pct(|| prepared_waiter_is_never_left_blocked(false), 50_000, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_timeout_and_wake() {
    shuttle::check_random(timeout_and_wake_take_the_sleeper_once, 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_kill_and_wake() {
    shuttle::check_random(kill_and_wake_take_each_sleeper_once, 3000);
}
