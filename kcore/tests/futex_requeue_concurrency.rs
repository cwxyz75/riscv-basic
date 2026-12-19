//! OF4: a requeue moves sleepers between two buckets under both bucket locks (the lower first), and nothing is lost to a wake, a give-up or the end of
//! the process that races it. Unlike `futex_concurrency.rs`, which puts the whole table under one lock, this table has a lock for each of its buckets (64 and 256 here),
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

use kcore::aspace::VmoRef;
use kcore::futex::{bucket_of, Buckets, FutexTable, Futexes, Key, ProcIndex, ALL_BITS};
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
    fn new(n: usize) -> Locks {
        Locks {
            buckets: (0..n).map(|b| Mutex::new(Futexes::at(b as u32))).collect(),
            epoch: AtomicU64::new(0),
        }
    }
}

struct Held(Locks);

impl Buckets for Held {
    fn count(&self) -> usize {
        self.0.buckets.len()
    }
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut Futexes) -> R) -> R {
        f(&mut self.0.buckets[b].lock().unwrap())
    }
    fn requeue_epoch(&self) -> &AtomicU64 {
        &self.0.epoch
    }
}

type Table = FutexTable<Held>;

/// The buckets of the plain tests; `N256` is the larger table the same races run on (KSC3: the count follows the harts, and nothing caps at 64).
const N64: usize = 64;
const N256: usize = 256;

/// A VMO as the host tests name one: its place and its uid the same number.
fn vmo(n: u64) -> VmoRef {
    VmoRef { id: n, uid: n }
}

fn table(n: usize) -> Arc<Table> {
    Arc::new(FutexTable::new(Held(Locks::new(n))))
}

/// Two shared keys whose buckets are in the order asked for: `first_is_lower` is whether the requeue's source bucket is below its destination's (a sweep of
/// the buckets upwards meets a sleeper that a requeue moves down after it has passed, only when the source is the higher).
fn keys(n: usize, first_is_lower: bool) -> (Key, Key) {
    for first in (0x40..0x80u64).step_by(4) {
        let a = Key::shared(vmo(7), first);
        for off in (0x84..0x4000u64).step_by(4) {
            let b = Key::shared(vmo(7), off);
            // (in a table of more than 64 buckets, buckets of two words of a process's index: the bit a requeue clears and the one it sets are not in one word)
            if bucket_of(a, n) != bucket_of(b, n)
                && (bucket_of(a, n) < bucket_of(b, n)) == first_is_lower
                && (n <= 64 || bucket_of(a, n) / 64 != bucket_of(b, n) / 64)
            {
                return (a, b);
            }
        }
    }
    unreachable!("two keys in two buckets")
}

/// The sleepers on both keys plus `extra`, which is read while both of their buckets are held (the lower first, as the requeue takes them).
fn on_both(t: &Table, k1: Key, k2: Key, extra: impl FnOnce() -> usize) -> usize {
    let (b1, b2) = (t.bucket_of(k1), t.bucket_of(k2));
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
fn requeue_conserves_sleepers(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n);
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
fn give_up_finds_a_requeued_sleeper(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n);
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
fn destroy_takes_requeued_sleepers(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n);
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

/// SFU3 (the bound): requeues of **other** processes' sleepers, whatever their number, make the end of a process no longer than the one pass.
fn unrelated_requeues_add_no_pass(n: usize) {
    let (k1, k2) = keys(n, true);
    let (u1, u2) = (Key::shared(vmo(8), 0x1000), Key::shared(vmo(8), 0x2000));
    let t = table(n);
    let (mine, theirs) = (ProcIndex::new(n).unwrap(), ProcIndex::new(n).unwrap());
    t.enqueue_indexed(k1, (5, ALL_BITS), 1, Some(&mine), || true)
        .unwrap()
        .unwrap();
    for w in [20u64, 21] {
        t.enqueue_indexed(u1, (6, ALL_BITS), w, Some(&theirs), || true)
            .unwrap()
            .unwrap();
    }
    let ta = t.clone();
    let a = thread::spawn(move || {
        ta.requeue((u1, u2), (0, 1), || true, |_| {}).unwrap();
        ta.requeue((u2, u1), (0, 1), || true, |_| {}).unwrap();
        ta.requeue((u1, u2), (0, 2), || true, |_| {}).unwrap();
    });
    let passes = t.forget_process_quiet_passes(5, &mine);
    a.join().unwrap();
    let _ = k2;
    assert_eq!(
        passes, 1,
        "an unrelated requeue made the end of a process go round again"
    );
    assert_eq!(t.len(), 2, "only the dead process's sleeper left");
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
    let (k1, k2) = keys(N64, first_is_lower);
    let t = table(N64);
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
    model(|| requeue_conserves_sleepers(N64, false));
}
#[cfg(loom)]
#[test]
fn loom_requeue_conserves_sleepers_up() {
    model(|| requeue_conserves_sleepers(N64, true));
}
#[cfg(loom)]
#[test]
fn loom_give_up_finds_a_requeued_sleeper() {
    model(|| give_up_finds_a_requeued_sleeper(N64, false));
}
#[cfg(loom)]
#[test]
fn loom_unrelated_requeues_add_no_pass() {
    model(|| unrelated_requeues_add_no_pass(N256));
}
#[cfg(loom)]
#[test]
fn loom_destroy_takes_requeued_sleepers() {
    model(|| destroy_takes_requeued_sleepers(N64, false));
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
    shuttle::check_random(|| requeue_conserves_sleepers(N64, false), 3000);
    shuttle::check_random(|| requeue_conserves_sleepers(N64, true), 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_unrelated_requeues_add_no_pass() {
    shuttle::check_random(|| unrelated_requeues_add_no_pass(N256), 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_give_up_finds_a_requeued_sleeper() {
    shuttle::check_random(|| give_up_finds_a_requeued_sleeper(N64, false), 3000);
    shuttle::check_random(|| give_up_finds_a_requeued_sleeper(N64, true), 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_destroy_takes_requeued_sleepers() {
    shuttle::check_random(|| destroy_takes_requeued_sleepers(N64, false), 3000);
    shuttle::check_random(|| destroy_takes_requeued_sleepers(N64, true), 3000);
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
    let k1 = Key::shared(vmo(7), 0x40);
    let mut pair = None;
    'found: for o2 in (0x44..0x1000u64).step_by(4) {
        for o3 in (0x44..0x1000u64).step_by(4) {
            let (k2, k3) = (Key::shared(vmo(7), o2), Key::shared(vmo(7), o3));
            if bucket_of(k3, N64) < bucket_of(k2, N64)
                && bucket_of(k2, N64) != bucket_of(k1, N64)
                && bucket_of(k3, N64) != bucket_of(k1, N64)
            {
                pair = Some((k2, k3));
                break 'found;
            }
        }
    }
    let (k2, k3) = pair.expect("three futexes in three buckets, the third below the second");
    let t = table(N64);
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

/// KSC3: the same races on a table of 256 buckets (the count follows the harts; nothing caps at 64).
#[cfg(loom)]
#[test]
fn loom_requeue_conserves_sleepers_at_256_buckets() {
    model(|| requeue_conserves_sleepers(N256, false));
}
#[cfg(loom)]
#[test]
fn loom_give_up_finds_a_requeued_sleeper_at_256_buckets() {
    model(|| give_up_finds_a_requeued_sleeper(N256, true));
}
#[cfg(shuttle)]
#[test]
fn shuttle_the_races_at_256_buckets() {
    for lower in [false, true] {
        shuttle::check_random(move || requeue_conserves_sleepers(N256, lower), 3000);
        shuttle::check_random(move || give_up_finds_a_requeued_sleeper(N256, lower), 3000);
        shuttle::check_random(move || destroy_takes_requeued_sleepers(N256, lower), 3000);
    }
}

/// The end of a process by its index (`forget_process_quiet`) while a requeue moves its sleepers, a shared futex's, from one bucket to another, the
/// requeue made by another process (which reaches the process's index only through the sleepers' records): every sleeper of the process is taken out,
/// the index is empty, and nothing is left, whichever bucket is lower (the sweep that has passed the destination finds the sleeper there on its second look).
fn quiet_destroy_by_index_takes_requeued_sleepers(n: usize, first_is_lower: bool) {
    quiet_destroy_of(n, first_is_lower, 2);
}

/// `quiet_destroy_by_index_takes_requeued_sleepers` with `sleepers` of them: with one, the moment the requeue has taken it out of the first bucket and not
/// yet put it in the second leaves the process's index empty unless the destination's bit is set first.
fn quiet_destroy_of(n: usize, first_is_lower: bool, sleepers: u64) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n);
    let index = ProcIndex::new(n).unwrap();
    for w in 1..=sleepers {
        t.enqueue_indexed(k1, (5, ALL_BITS), w, Some(&index), || true)
            .unwrap()
            .unwrap();
    }
    let ta = t.clone();
    let a = thread::spawn(move || {
        ta.requeue((k1, k2), (0, sleepers), || true, |_| {})
            .unwrap()
            .unwrap()
    });
    t.forget_process_quiet(5, &index);
    a.join().unwrap();
    assert!(t.is_empty(), "a sleeper of the dead process was missed: n={n} lower={first_is_lower} sleepers={sleepers} idx={}", index.count());
    assert!(
        index.is_empty(),
        "the process's index names a bucket it has no sleeper in"
    );
}

#[cfg(loom)]
#[test]
fn loom_quiet_destroy_by_index_takes_requeued_sleepers() {
    model(|| quiet_destroy_by_index_takes_requeued_sleepers(N64, false));
}
#[cfg(loom)]
#[test]
fn loom_quiet_destroy_by_index_takes_requeued_sleepers_at_256_buckets() {
    model(|| quiet_destroy_by_index_takes_requeued_sleepers(N256, false));
}
#[cfg(shuttle)]
#[test]
fn shuttle_quiet_destroy_by_index_takes_requeued_sleepers() {
    for n in [N64, N256] {
        shuttle::check_random(
            move || quiet_destroy_by_index_takes_requeued_sleepers(n, false),
            3000,
        );
        shuttle::check_random(
            move || quiet_destroy_by_index_takes_requeued_sleepers(n, true),
            3000,
        );
    }
}

#[cfg(loom)]
#[test]
fn loom_quiet_destroy_of_one_requeued_sleeper() {
    for lower in [false, true] {
        model(move || quiet_destroy_of(N64, lower, 1));
        model(move || quiet_destroy_of(N256, lower, 1));
    }
}
#[cfg(shuttle)]
#[test]
fn shuttle_quiet_destroy_of_one_requeued_sleeper() {
    for n in [N64, N256] {
        for lower in [false, true] {
            shuttle::check_random(move || quiet_destroy_of(n, lower, 1), 3000);
        }
    }
}

/// Two sleepers of two processes, requeued in one call: the end of the second's process (whose sleeper is moved after the first's) finds it. The epoch is
/// bumped before each sleeper's detach, so a reader that began after the first sleeper's bump sees the count change for the second's clearing.
fn quiet_destroy_of_the_second_processs_sleeper(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n);
    let (p5, p6) = (ProcIndex::new(n).unwrap(), ProcIndex::new(n).unwrap());
    t.enqueue_indexed(k1, (5, ALL_BITS), 1, Some(&p5), || true)
        .unwrap()
        .unwrap();
    t.enqueue_indexed(k1, (6, ALL_BITS), 2, Some(&p6), || true)
        .unwrap()
        .unwrap();
    let ta = t.clone();
    let a = thread::spawn(move || {
        ta.requeue((k1, k2), (0, 2), || true, |_| {})
            .unwrap()
            .unwrap()
    });
    t.forget_process_quiet(6, &p6);
    a.join().unwrap();
    t.forget_process_quiet(5, &p5);
    assert!(t.is_empty(), "the second process's sleeper was missed");
}

#[cfg(loom)]
#[test]
fn loom_quiet_destroy_of_the_second_processs_sleeper() {
    for lower in [false, true] {
        model(move || quiet_destroy_of_the_second_processs_sleeper(N256, lower));
    }
}
#[cfg(shuttle)]
#[test]
fn shuttle_quiet_destroy_of_the_second_processs_sleeper() {
    for lower in [false, true] {
        shuttle::check_random(
            move || quiet_destroy_of_the_second_processs_sleeper(N256, lower),
            3000,
        );
    }
}

/// A sleeper that gives up while a requeue sends it to a second bucket and back (the second requeue's destination is the bucket the first left): the
/// look from its own bucket may pass the first before the sleeper returns to it, and finds it only by looking again (the requeue epoch moved).
fn give_up_finds_a_sleeper_requeued_there_and_back(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n);
    let mark = t
        .enqueue_if(k1, (1, ALL_BITS), 9, || true)
        .unwrap()
        .unwrap();
    let ta = t.clone();
    let a = thread::spawn(move || {
        ta.requeue((k1, k2), (0, 1), || true, |_| {})
            .unwrap()
            .unwrap();
        ta.requeue((k2, k1), (0, 1), || true, |_| {})
            .unwrap()
            .unwrap();
    });
    let left = t.leave(k1, mark, 9);
    a.join().unwrap();
    assert!(left, "the sleeper was not found to be taken out");
    assert!(
        t.is_empty(),
        "an entry is left for a thread that is no longer asleep"
    );
}

#[cfg(loom)]
#[test]
fn loom_give_up_finds_a_sleeper_requeued_there_and_back() {
    for lower in [false, true] {
        model(move || give_up_finds_a_sleeper_requeued_there_and_back(N64, lower));
    }
}
#[cfg(shuttle)]
#[test]
fn shuttle_give_up_finds_a_sleeper_requeued_there_and_back() {
    for n in [N64, N256] {
        for lower in [false, true] {
            shuttle::check_random(
                move || give_up_finds_a_sleeper_requeued_there_and_back(n, lower),
                3000,
            );
        }
    }
}
