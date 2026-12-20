//! OF4, NR10: a requeue moves sleepers between two buckets under both bucket locks (the lower first), and nothing is lost to a wake or a give-up that races
//! it. Unlike `futex_concurrency.rs`, which puts the whole table under one lock, this table has a lock for each of its buckets (64 and 256 here),
//! as the kernel's has, so a requeue, a wake and a give-up really do interleave. A sleeper is its thread's own node (made before the model's threads run), which
//! says the bucket it is in: a requeue writes it under both locks, and a sleeper that gives up takes the bucket it reads in its node, and again if a requeue moved
//! it before it had the lock.
//!
//! * conservation: while both buckets are locked, the sleepers on the two keys and the ones already woken add up to the ones there were (a requeue that
//!   detached under one lock and attached under the other would show a sleeper in neither), and a node is linked in exactly one place, the one it names;
//! * a wait, a requeue and a give-up of the same sleeper race: the node is linked in exactly one place at every step, the give-up finds it (`Home` or `Moved`,
//!   as the requeue did or did not move it first), and nothing is left;
//! * a requeue races a wake: no sleeper is lost, none is woken twice, and none is left both queued and woken;
//! * a sleeper that gives up finds itself wherever requeues put it, however many times and however they interleave with its look, and a requeued sleeper is not
//!   taken for woken;
//! * a requeued sleeper is woken by a wake of the new word, and is never left blocked (the park protocol of `futex_concurrency.rs`).
//!
//! Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test futex_requeue_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test futex_requeue_concurrency
//! (`make os-models` does both, and the negative controls below it). Without either cfg this file is empty.
#![cfg(any(loom, shuttle))]

use kcore::aspace::VmoRef;
use kcore::futex::{
    bucket_of, Arena, Buckets, FutexNode, FutexTable, Futexes, Key, Left, ALL_BITS,
};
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

/// The kernel's table, in miniature: one lock for each bucket (nested for a requeue by `FutexTable`, lower first), and the nodes of the threads.
struct Locks {
    buckets: Vec<Mutex<Futexes>>,
    nodes: Arena,
}

impl Locks {
    fn new(n: usize, tids: &[u64]) -> Locks {
        Locks {
            buckets: (0..n).map(|b| Mutex::new(Futexes::at(b as u32))).collect(),
            nodes: Arena::of(tids.iter().copied()),
        }
    }
}

struct Held(Locks);

impl Buckets for Held {
    type N = Arena;
    fn nodes(&self) -> &Arena {
        &self.0.nodes
    }
    fn count(&self) -> usize {
        self.0.buckets.len()
    }
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut Futexes) -> R) -> R {
        f(&mut self.0.buckets[b].lock().unwrap())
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

/// A table of `n` buckets with a node for each thread of `tids` (made here, before the model's threads run).
fn table(n: usize, tids: &[u64]) -> Arc<Table> {
    Arc::new(FutexTable::new(Held(Locks::new(n, tids))))
}

/// The node of thread `who`.
fn node(t: &Table, who: u64) -> &'static FutexNode {
    t.buckets_ref().0.nodes.get(who).unwrap()
}

/// Thread `who` waits on `key` (the word is as it expects).
fn wait(t: &Table, key: Key, who: u64) {
    assert!(t.enqueue_if(key, ALL_BITS, node(t, who), || true));
}

/// Two shared keys whose buckets are in the order asked for: `first_is_lower` is whether the requeue's source bucket is below its destination's.
fn keys(n: usize, first_is_lower: bool) -> (Key, Key) {
    for first in (0x40..0x80u64).step_by(4) {
        let a = Key::shared(vmo(7), first);
        for off in (0x84..0x4000u64).step_by(4) {
            let b = Key::shared(vmo(7), off);
            if bucket_of(a, n) != bucket_of(b, n)
                && (bucket_of(a, n) < bucket_of(b, n)) == first_is_lower
            {
                return (a, b);
            }
        }
    }
    unreachable!("two keys in two buckets")
}

/// What `watch` sees while both buckets of the two keys are held (the lower first, as the requeue takes them): the sleepers on the two keys, `extra` (read
/// inside the locks) and the answer of `look`; every node in either bucket names it (`Futexes::audit`).
fn on_both<R>(
    t: &Table,
    k1: Key,
    k2: Key,
    extra: impl FnOnce() -> usize,
    look: impl FnOnce() -> R,
) -> (usize, R) {
    let (b1, b2) = (t.bucket_of(k1), t.bucket_of(k2));
    if b1 == b2 {
        return t.with_key(k1, |f, n| {
            f.audit(n).unwrap();
            (f.queued_on(n, k1) + f.queued_on(n, k2) + extra(), look())
        });
    }
    let (lo_k, hi_k) = if b1 < b2 { (k1, k2) } else { (k2, k1) };
    t.with_key(lo_k, |lo, n| {
        t.with_key(hi_k, |hi, _| {
            lo.audit(n).unwrap();
            hi.audit(n).unwrap();
            (
                lo.queued_on(n, lo_k) + hi.queued_on(n, hi_k) + extra(),
                look(),
            )
        })
    })
}

/// A requeue of two sleepers, a wake of the destination and a watcher of both: at every instant both buckets are held, the sleepers on the two keys and the
/// ones woken are the two there were.
fn requeue_conserves_sleepers(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n, &[1, 2]);
    for w in [1u64, 2] {
        wait(&t, k1, w);
    }
    let woken = Arc::new(AtomicU32::new(0));
    let (ta, tb, tw) = (t.clone(), t.clone(), t.clone());
    let wb = woken.clone();
    let a = thread::spawn(move || ta.requeue((k1, k2), (0, 2), || true, |_| {}).unwrap());
    let b = thread::spawn(move || {
        // (the wake of the destination counts what it takes inside its locked section, so a watcher that holds the bucket sees it counted)
        tb.wake_with(k2, 1, ALL_BITS, |p| {
            wb.fetch_add(p.len() as u32, Ordering::SeqCst);
        })
    });
    let (seen, _) = on_both(&tw, k1, k2, || woken.load(Ordering::SeqCst) as usize, || ());
    assert_eq!(
        seen, 2,
        "a sleeper was in neither queue while the buckets were held"
    );
    let (w, moved) = a.join().unwrap();
    let woke = b.join().unwrap();
    assert_eq!((w, moved), (0, 2));
    assert_eq!(
        on_both(&t, k1, k2, || woke, || ()).0,
        2,
        "a sleeper was lost"
    );
    assert_eq!(woken.load(Ordering::SeqCst) as usize, woke);
}

/// A sleeper that gives up (its deadline, a kill) while a requeue moves it: it is found and taken out wherever it is, and nothing of it is left.
fn give_up_finds_a_requeued_sleeper(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n, &[9]);
    wait(&t, k1, 9);
    let ta = t.clone();
    let a = thread::spawn(move || ta.requeue((k1, k2), (0, 1), || true, |_| {}).unwrap());
    let left = t.leave(k1, node(&t, 9));
    a.join().unwrap();
    assert!(left, "the sleeper was not found to be taken out");
    assert!(
        t.is_empty(),
        "an entry is left for a thread that is no longer asleep"
    );
}

/// A wait, a requeue and a give-up of one sleeper race: the sleeper (a thread) waits on `k1` and gives up (its deadline); a requeue of `k1` to `k2` runs in
/// between, before, or after; a watcher looks at both buckets with both held. At every look the node is linked in exactly one place, the one it names, or is
/// not linked at all; the give-up finds it, `Home` if the requeue did not move it first and `Moved` if it did; nothing is left.
fn a_wait_a_requeue_and_a_give_up_of_one_sleeper(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n, &[9]);
    let (ts, tr) = (t.clone(), t.clone());
    let sleeper = thread::spawn(move || {
        let me = node(&ts, 9);
        assert!(ts.enqueue_if(k1, ALL_BITS, me, || true));
        ts.leave_at(k1, me)
    });
    let requeuer = thread::spawn(move || tr.requeue((k1, k2), (0, 1), || true, |_| {}).unwrap());
    for _ in 0..2 {
        let me = node(&t, 9);
        let (count, queued) = on_both(&t, k1, k2, || 0, || me.is_queued());
        assert_eq!(
            count,
            usize::from(queued),
            "the sleeper is linked in exactly one place, or not at all"
        );
    }
    let left = sleeper.join().unwrap();
    let (woken, moved) = requeuer.join().unwrap();
    assert_eq!(woken, 0);
    assert_eq!(
        left,
        if moved == 1 { Left::Moved } else { Left::Home },
        "the give-up found the sleeper where the requeue left it"
    );
    assert!(
        t.is_empty(),
        "an entry is left for a thread that is no longer asleep"
    );
    assert!(!node(&t, 9).is_queued());
}

/// A requeue races two wakes of the two keys (and a watcher of both): three sleepers on `k1`; the requeue wakes one and moves one; a waker wakes one of `k1`, then
/// one of `k2`. No sleeper is lost or woken twice, none is left both queued and woken, and while both buckets are held the sleepers queued on the two keys and
/// the ones woken are the three there were.
fn a_requeue_races_wakes(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n, &[1, 2, 3]);
    for w in [1u64, 2, 3] {
        wait(&t, k1, w);
    }
    let woken = Arc::new(Mutex::new(Vec::<u64>::new()));
    let count = Arc::new(AtomicU32::new(0));
    let (ta, tb) = (t.clone(), t.clone());
    let (wa, wb) = (woken.clone(), woken.clone());
    let (ca, cb) = (count.clone(), count.clone());
    let a = thread::spawn(move || {
        ta.requeue(
            (k1, k2),
            (1, 1),
            || true,
            |p| {
                wa.lock().unwrap().extend_from_slice(p);
                ca.fetch_add(p.len() as u32, Ordering::SeqCst);
            },
        )
        .unwrap()
    });
    let b = thread::spawn(move || {
        for k in [k1, k2] {
            tb.wake_with(k, 1, ALL_BITS, |p| {
                wb.lock().unwrap().extend_from_slice(p);
                cb.fetch_add(p.len() as u32, Ordering::SeqCst);
            });
        }
    });
    let (seen, _) = on_both(&t, k1, k2, || count.load(Ordering::SeqCst) as usize, || ());
    assert_eq!(
        seen, 3,
        "a sleeper was in neither queue, or in both, while the buckets were held"
    );
    a.join().unwrap();
    b.join().unwrap();
    let mut woken = woken.lock().unwrap().clone();
    woken.sort();
    let before = woken.len();
    woken.dedup();
    assert_eq!(woken.len(), before, "a sleeper was woken twice: {woken:?}");
    let asleep: Vec<u64> = (1..=3).filter(|&w| node(&t, w).is_queued()).collect();
    assert_eq!(
        asleep.len() + woken.len(),
        3,
        "a sleeper was lost: asleep {asleep:?}, woken {woken:?}"
    );
    assert!(
        asleep.iter().all(|w| !woken.contains(w)),
        "a sleeper was queued and woken"
    );
    assert_eq!(t.len(), asleep.len());
}

/// The parking state of one thread (SCHED-SMP-SPEC 3.7), reduced, as in `futex_concurrency.rs`.
const IDLE: u32 = 0;
const PREPARED: u32 = 1;
const NOTIFIED: u32 = 2;
const BLOCKED: u32 = 3;

fn notify(park: &AtomicU32) {
    // (the waker's compare-and-swap of the park word is a full barrier on the machine, after the store of the sleeper's state before it: see `futex_concurrency.rs`)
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

/// The sleeper's loop (`wait_deadline_futex`): prepare, then look at the table. `keyed_only` is the mistake of looking for the sleeper under the key it
/// queued on and nowhere else, which takes a sleeper a requeue has moved for one that was woken. Returns whether it ended up blocked.
fn sleep_loop(
    t: &Table,
    park: &AtomicU32,
    (key, who): (Key, u64),
    keyed_only: bool,
) -> (bool, bool) {
    for _ in 0..4 {
        park.store(PREPARED, Ordering::SeqCst);
        // (the look is of the node's state, with no lock: the prepared state is made visible first, as in `futex_concurrency.rs`)
        kcore::sync::fence(Ordering::SeqCst);
        let queued = if keyed_only {
            t.with_key(key, |f, n| f.order_on(n, key).contains(&who))
        } else {
            t.still_queued(node(t, who))
        };
        if !queued {
            park.store(IDLE, Ordering::SeqCst);
            // (it takes itself for woken: the wake has to have taken it out by now: its node is not linked any more. The wake's own note comes a moment later,
            // from inside the callback that follows the node's last touch)
            assert!(
                !node(t, who).is_queued(),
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
    let t = table(N64, &[7]);
    let park = Arc::new(AtomicU32::new(IDLE));
    wait(&t, k1, 7);
    let (ta, pa) = (t.clone(), park.clone());
    let a = thread::spawn(move || {
        ta.requeue((k1, k2), (0, 1), || true, |_| {}).unwrap();
        let mut n = 0;
        ta.wake_with(k2, 1, ALL_BITS, |p| {
            n += p.len();
            notify(&pa); // (the kernel wakes with the bucket held: the dequeue is first either way)
        });
        n
    });
    let (blocked, _) = sleep_loop(&t, &park, (k1, 7), keyed_only);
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
fn loom_a_wait_a_requeue_and_a_give_up_of_one_sleeper() {
    for lower in [false, true] {
        model(move || a_wait_a_requeue_and_a_give_up_of_one_sleeper(N64, lower));
    }
}
#[cfg(loom)]
#[test]
fn loom_a_requeue_races_wakes() {
    for lower in [false, true] {
        model(move || a_requeue_races_wakes(N64, lower));
    }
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
fn shuttle_give_up_finds_a_requeued_sleeper() {
    shuttle::check_random(|| give_up_finds_a_requeued_sleeper(N64, false), 3000);
    shuttle::check_random(|| give_up_finds_a_requeued_sleeper(N64, true), 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_wait_a_requeue_and_a_give_up_of_one_sleeper() {
    for n in [N64, N256] {
        for lower in [false, true] {
            shuttle::check_random(
                move || a_wait_a_requeue_and_a_give_up_of_one_sleeper(n, lower),
                3000,
            );
        }
    }
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_requeue_races_wakes() {
    for n in [N64, N256] {
        for lower in [false, true] {
            shuttle::check_random(move || a_requeue_races_wakes(n, lower), 3000);
        }
    }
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
    // (PCT: the wake that runs between the sleeper's look and its prepare is many steps, which random scheduling meets too rarely, as in `futex_concurrency.rs`)
    shuttle::check_pct(
        || requeued_sleeper_is_woken_by_the_new_word(true, true),
        3000,
        3,
    );
}

/// A sleeper already moved once (`k1` to `k2`) is moved again (`k2` to `k3`, a LOWER bucket than `k2`'s) while it gives up or asks whether it is still
/// asleep: its node names the bucket it is in, so the give-up that read `k2`'s bucket before the second requeue finds the node moved when it has the lock, and
/// looks again at `k3`'s (a give-up that does not look again, the negative control `fault-futex-requeue-no-bucket`, takes the wrong bucket).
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
    let t = table(N64, &[9]);
    wait(&t, k1, 9);
    t.requeue((k1, k2), (0, 1), || true, |_| {}).unwrap();
    let ta = t.clone();
    let a = thread::spawn(move || ta.requeue((k2, k3), (0, 1), || true, |_| {}).unwrap());
    if remove {
        let left = t.leave(k1, node(&t, 9));
        a.join().unwrap();
        assert!(left, "a twice-requeued sleeper was not found by leave");
        assert!(t.is_empty());
    } else {
        let queued = t.still_queued(node(&t, 9));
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
        shuttle::check_random(move || kill_takes_requeued_sleepers(N256, lower), 3000);
    }
}

/// A kill: the threads of a process give up their waits (each leaves the table as it dies, with the key it queued on) while a requeue moves them from one bucket
/// to another: every sleeper is found where it is and taken out, and nothing is left, whichever bucket is lower.
fn kill_takes_requeued_sleepers(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n, &[1, 2]);
    for w in [1u64, 2] {
        wait(&t, k1, w);
    }
    let ta = t.clone();
    let a = thread::spawn(move || ta.requeue((k1, k2), (0, 2), || true, |_| {}).unwrap());
    let gone: Vec<bool> = [1u64, 2]
        .into_iter()
        .map(|w| t.leave(k1, node(&t, w)))
        .collect();
    a.join().unwrap();
    assert_eq!(
        gone,
        [true, true],
        "a sleeper of the dead process was missed"
    );
    assert!(t.is_empty(), "an entry is left for a dead thread");
}

#[cfg(loom)]
#[test]
fn loom_kill_takes_requeued_sleepers() {
    model(|| kill_takes_requeued_sleepers(N64, false));
    model(|| kill_takes_requeued_sleepers(N256, true));
}
#[cfg(shuttle)]
#[test]
fn shuttle_kill_takes_requeued_sleepers() {
    for n in [N64, N256] {
        shuttle::check_random(move || kill_takes_requeued_sleepers(n, false), 3000);
        shuttle::check_random(move || kill_takes_requeued_sleepers(n, true), 3000);
    }
}

/// A sleeper that gives up while a requeue sends it to a second bucket and back (the second requeue's destination is the bucket the first left): the give-up
/// that read its node's bucket before the first requeue has that bucket's lock after both, and finds the node where it was: it looks again until the node is
/// in the bucket it holds, and the sleeper is found, and nothing is left.
fn give_up_finds_a_sleeper_requeued_there_and_back(n: usize, first_is_lower: bool) {
    let (k1, k2) = keys(n, first_is_lower);
    let t = table(n, &[9]);
    wait(&t, k1, 9);
    let ta = t.clone();
    let a = thread::spawn(move || {
        ta.requeue((k1, k2), (0, 1), || true, |_| {}).unwrap();
        ta.requeue((k2, k1), (0, 1), || true, |_| {}).unwrap();
    });
    let left = t.leave(k1, node(&t, 9));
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
