//! OF4: a requeue moves sleepers between two buckets under both bucket locks (the lower first), and nothing is lost to a wake, a give-up or the end of
//! the process that races it. Unlike `futex_concurrency.rs`, which puts the whole table under one lock, this table has a lock for each of its 64 buckets,
//! as the kernel's has, so a requeue, a wake and a destroy really do interleave.
//!
//! * conservation: while both buckets are locked, the sleepers on the two keys and the ones already woken add up to the ones there were (a requeue that
//!   detached under one lock and attached under the other would show a sleeper in neither);
//! * a sleeper that gives up with the key and the mark it queued with finds itself wherever a requeue put it, and a requeued sleeper is not taken for woken;
//! * the end of a process takes every sleeper of it, from whichever bucket it is in when the sweep gets there;
//! * a requeued sleeper is woken by a wake of the new word, and is never left blocked (the park protocol of `futex_concurrency.rs`).
//!
//! Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test futex_requeue_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test futex_requeue_concurrency
//! (`make os-models` does both, and the negative controls below it). Without either cfg this file is empty.
#![cfg(any(loom, shuttle))]

use kcore::futex::{bucket_of, Buckets, FutexTable, Futexes, Key, ALL_BITS, BUCKETS};
use kcore::sync::{AtomicU32, AtomicU64, Ordering};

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

/// The kernel's table, in miniature: one lock for each bucket (nested for a requeue by `FutexTable`, lower first), and the epoch the requeue counts in.
struct Locks {
    buckets: Vec<Mutex<Futexes>>,
    epoch: AtomicU64,
}

impl Locks {
    fn new() -> Locks {
        Locks {
            buckets: (0..BUCKETS).map(|_| Mutex::new(Futexes::new())).collect(),
            epoch: AtomicU64::new(0),
        }
    }
}

struct Held(Locks);

impl Buckets for Held {
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut Futexes) -> R) -> R {
        f(&mut self.0.buckets[b].lock().unwrap())
    }
    fn requeue_epoch(&self) -> &AtomicU64 {
        &self.0.epoch
    }
}

type Table = FutexTable<Held>;

fn table() -> Arc<Table> {
    Arc::new(FutexTable::new(Held(Locks::new())))
}

/// Two shared keys whose buckets are in the order asked for: `first_is_lower` is whether the requeue's source bucket is below its destination's (a sweep of
/// the buckets upwards meets a sleeper that a requeue moves down after it has passed, only when the source is the higher).
fn keys(first_is_lower: bool) -> (Key, Key) {
    let a = Key::shared(7, 0x40);
    for off in (0x44..0x4000u64).step_by(4) {
        let b = Key::shared(7, off);
        if bucket_of(a) != bucket_of(b) && (bucket_of(a) < bucket_of(b)) == first_is_lower {
            return (a, b);
        }
    }
    unreachable!("two keys in two buckets")
}

/// The sleepers on both keys plus `extra`, which is read while both of their buckets are held (the lower first, as the requeue takes them).
fn on_both(t: &Table, k1: Key, k2: Key, extra: impl FnOnce() -> usize) -> usize {
    let (b1, b2) = (bucket_of(k1), bucket_of(k2));
    if b1 == b2 {
        return t.with_key(k1, |f| f.queued_on(k1) + f.queued_on(k2) + extra());
    }
    let (lo_k, hi_k) = if b1 < b2 { (k1, k2) } else { (k2, k1) };
    t.with_key(lo_k, |lo| {
        t.with_key(hi_k, |hi| lo.queued_on(lo_k) + hi.queued_on(hi_k) + extra())
    })
}

/// A requeue of two sleepers, a wake of the destination and a watcher of both: at every instant both buckets are held, the sleepers on the two keys and the
/// ones woken are the two there were.
fn requeue_conserves_sleepers(first_is_lower: bool) {
    let (k1, k2) = keys(first_is_lower);
    let t = table();
    for w in [1u64, 2] {
        t.enqueue_if(k1, (w, ALL_BITS), w, || true)
            .unwrap()
            .unwrap();
    }
    let woken = Arc::new(AtomicU32::new(0));
    let (ta, tb, tw) = (t.clone(), t.clone(), t.clone());
    let wb = woken.clone();
    let a = thread::spawn(move || {
        ta.requeue((k1, k2), (0, 2), || true, |_| {})
            .unwrap()
            .unwrap()
    });
    let b = thread::spawn(move || {
        // (the wake of the destination counts what it takes inside its locked section, so a watcher that holds the bucket sees it counted)
        tb.wake_with(k2, 1, ALL_BITS, |p| {
            wb.fetch_add(p.len() as u32, Ordering::SeqCst);
        })
    });
    let seen = on_both(&tw, k1, k2, || woken.load(Ordering::SeqCst) as usize);
    assert_eq!(
        seen, 2,
        "a sleeper was in neither queue while the buckets were held"
    );
    let (w, moved) = a.join().unwrap();
    let woke = b.join().unwrap();
    assert_eq!((w, moved), (0, 2));
    assert_eq!(on_both(&t, k1, k2, || woke), 2, "a sleeper was lost");
    assert_eq!(woken.load(Ordering::SeqCst) as usize, woke);
}

/// A sleeper that gives up (its deadline, a kill) while a requeue moves it, with the key and the mark it queued with: it is found and taken out
/// wherever it is, and nothing of it is left.
fn give_up_finds_a_requeued_sleeper(first_is_lower: bool) {
    let (k1, k2) = keys(first_is_lower);
    let t = table();
    let mark = t
        .enqueue_if(k1, (1, ALL_BITS), 9, || true)
        .unwrap()
        .unwrap();
    let ta = t.clone();
    let a = thread::spawn(move || {
        ta.requeue((k1, k2), (0, 1), || true, |_| {})
            .unwrap()
            .unwrap()
    });
    let left = t.leave(k1, mark, 9);
    a.join().unwrap();
    assert!(left, "the sleeper was not found to be taken out");
    assert!(
        t.is_empty(),
        "an entry is left for a thread that is no longer asleep"
    );
}

/// The end of a process (`forget_process`) while a requeue moves its sleepers between buckets: every sleeper is taken out, and reported once.
fn destroy_takes_requeued_sleepers(first_is_lower: bool) {
    let (k1, k2) = keys(first_is_lower);
    let t = table();
    for w in [1u64, 2] {
        t.enqueue_if(k1, (5, ALL_BITS), w, || true)
            .unwrap()
            .unwrap();
    }
    let ta = t.clone();
    let a = thread::spawn(move || {
        ta.requeue((k1, k2), (0, 2), || true, |_| {})
            .unwrap()
            .unwrap()
    });
    let mut gone = t.forget_process(5);
    a.join().unwrap();
    gone.sort();
    assert_eq!(gone, [1, 2], "a sleeper of the dead process was missed");
    assert!(t.is_empty(), "an entry is left for a dead thread");
}

/// The parking state of one thread (SCHED-SMP-SPEC 3.7), reduced, as in `futex_concurrency.rs`.
const IDLE: u32 = 0;
const PREPARED: u32 = 1;
const NOTIFIED: u32 = 2;
const BLOCKED: u32 = 3;

fn notify(park: &AtomicU32) {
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

/// The sleeper's loop (`wait_deadline_futex`): prepare, then look at the table. `keyed_only` is the mistake of looking for the sleeper under the key it
/// queued on and nowhere else, which takes a sleeper a requeue has moved for one that was woken. Returns whether it ended up blocked.
fn sleep_loop(
    t: &Table,
    park: &AtomicU32,
    (key, mark, who): (Key, u64, u64),
    (keyed_only, dequeued): (bool, &AtomicU32),
) -> (bool, bool) {
    for _ in 0..4 {
        park.store(PREPARED, Ordering::SeqCst);
        let queued = if keyed_only {
            t.contains(key, who)
        } else {
            t.still_queued(key, mark, who)
        };
        if !queued {
            park.store(IDLE, Ordering::SeqCst);
            // (it takes itself for woken: the wake has to have taken it out by now, which it says inside its locked section)
            assert_eq!(
                dequeued.load(Ordering::SeqCst),
                1,
                "a requeued sleeper took itself for woken while it was still queued"
            );
            return (false, true);
        }
        if park.load(Ordering::SeqCst) == NOTIFIED {
            park.store(IDLE, Ordering::SeqCst);
            continue;
        }
        if park
            .compare_exchange(PREPARED, BLOCKED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return (true, false);
        }
    }
    (false, false)
}

/// A sleeper is on K1; a broadcast requeues it to K2 and then wakes K2 (the unlock of the mutex): the sleeper must end woken, never blocked with nobody to
/// wake it, and never take itself for woken while it is still queued.
fn requeued_sleeper_is_woken_by_the_new_word(first_is_lower: bool, keyed_only: bool) {
    let (k1, k2) = keys(first_is_lower);
    let t = table();
    let park = Arc::new(AtomicU32::new(IDLE));
    let mark = t
        .enqueue_if(k1, (1, ALL_BITS), 7, || true)
        .unwrap()
        .unwrap();
    let dequeued = Arc::new(AtomicU32::new(0));
    let (ta, pa, da) = (t.clone(), park.clone(), dequeued.clone());
    let a = thread::spawn(move || {
        ta.requeue((k1, k2), (0, 1), || true, |_| {})
            .unwrap()
            .unwrap();
        let mut n = 0;
        ta.wake_with(k2, 1, ALL_BITS, |p| {
            n += p.len();
            da.store(1, Ordering::SeqCst); // (inside the locked section: whoever finds the sleeper gone sees this)
            notify(&pa); // (the kernel wakes with the bucket held: the dequeue is first either way)
        });
        n
    });
    let (blocked, _) = sleep_loop(&t, &park, (k1, mark, 7), (keyed_only, &dequeued));
    let woke = a.join().unwrap();
    assert!(
        !(blocked && park.load(Ordering::SeqCst) == BLOCKED && woke == 1),
        "the sleeper was requeued and woken, and is still blocked: a lost wake"
    );
}

#[cfg(loom)]
fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(f);
}

#[cfg(loom)]
#[test]
fn loom_requeue_conserves_sleepers_down() {
    model(|| requeue_conserves_sleepers(false));
}
#[cfg(loom)]
#[test]
fn loom_requeue_conserves_sleepers_up() {
    model(|| requeue_conserves_sleepers(true));
}
#[cfg(loom)]
#[test]
fn loom_give_up_finds_a_requeued_sleeper() {
    model(|| give_up_finds_a_requeued_sleeper(false));
}
#[cfg(loom)]
#[test]
fn loom_destroy_takes_requeued_sleepers() {
    model(|| destroy_takes_requeued_sleepers(false));
}
#[cfg(loom)]
#[test]
fn loom_requeued_sleeper_is_woken_by_the_new_word() {
    model(|| requeued_sleeper_is_woken_by_the_new_word(true, false));
}
/// The negative control: a sleeper that looks only under the key it queued on takes a requeued sleeper for woken.
#[cfg(loom)]
#[test]
#[should_panic(expected = "took itself for woken")]
fn loom_keyed_look_takes_a_requeued_sleeper_for_woken() {
    model(|| requeued_sleeper_is_woken_by_the_new_word(true, true));
}

#[cfg(shuttle)]
#[test]
fn shuttle_requeue_conserves_sleepers() {
    shuttle::check_random(|| requeue_conserves_sleepers(false), 3000);
    shuttle::check_random(|| requeue_conserves_sleepers(true), 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_give_up_finds_a_requeued_sleeper() {
    shuttle::check_random(|| give_up_finds_a_requeued_sleeper(false), 3000);
    shuttle::check_random(|| give_up_finds_a_requeued_sleeper(true), 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_destroy_takes_requeued_sleepers() {
    shuttle::check_random(|| destroy_takes_requeued_sleepers(false), 3000);
    shuttle::check_random(|| destroy_takes_requeued_sleepers(true), 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_requeued_sleeper_is_woken_by_the_new_word() {
    shuttle::check_random(
        || requeued_sleeper_is_woken_by_the_new_word(true, false),
        3000,
    );
    shuttle::check_random(
        || requeued_sleeper_is_woken_by_the_new_word(false, false),
        3000,
    );
}
#[cfg(shuttle)]
#[test]
#[should_panic(expected = "took itself for woken")]
fn shuttle_keyed_look_takes_a_requeued_sleeper_for_woken() {
    shuttle::check_random(
        || requeued_sleeper_is_woken_by_the_new_word(true, true),
        3000,
    );
}

/// A sleeper already moved once (`k1` to `k2`) is moved again (`k2` to `k3`, a LOWER bucket than `k2`'s) while it gives up or asks whether it is still
/// asleep: the search that follows the first requeue to `k2` meets the second only through the epoch (it has looked at `k3`'s bucket before the sleeper
/// arrives there), and a search that looks once misses the sleeper (the negative control `fault-futex-search-one-pass`).
fn a_twice_requeued_sleeper_is_found(remove: bool) {
    let k1 = Key::shared(7, 0x40);
    let mut pair = None;
    'found: for o2 in (0x44..0x1000u64).step_by(4) {
        for o3 in (0x44..0x1000u64).step_by(4) {
            let (k2, k3) = (Key::shared(7, o2), Key::shared(7, o3));
            if bucket_of(k3) < bucket_of(k2)
                && bucket_of(k2) != bucket_of(k1)
                && bucket_of(k3) != bucket_of(k1)
            {
                pair = Some((k2, k3));
                break 'found;
            }
        }
    }
    let (k2, k3) = pair.expect("three futexes in three buckets, the third below the second");
    let t = table();
    let mark = t
        .enqueue_if(k1, (1, ALL_BITS), 9, || true)
        .unwrap()
        .unwrap();
    t.requeue((k1, k2), (0, 1), || true, |_| {})
        .unwrap()
        .unwrap();
    let ta = t.clone();
    let a = thread::spawn(move || {
        ta.requeue((k2, k3), (0, 1), || true, |_| {})
            .unwrap()
            .unwrap()
    });
    if remove {
        let left = t.leave(k1, mark, 9);
        a.join().unwrap();
        assert!(left, "a twice-requeued sleeper was not found by leave");
        assert!(t.is_empty());
    } else {
        let queued = t.still_queued(k1, mark, 9);
        a.join().unwrap();
        assert!(queued, "a twice-requeued sleeper took itself for woken");
    }
}

#[cfg(loom)]
#[test]
fn loom_a_twice_requeued_sleeper_is_found_by_leave() {
    model(|| a_twice_requeued_sleeper_is_found(true));
}
#[cfg(loom)]
#[test]
fn loom_a_twice_requeued_sleeper_is_found_by_still_queued() {
    model(|| a_twice_requeued_sleeper_is_found(false));
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_twice_requeued_sleeper_is_found() {
    shuttle::check_random(|| a_twice_requeued_sleeper_is_found(true), 3000);
    shuttle::check_random(|| a_twice_requeued_sleeper_is_found(false), 3000);
}
